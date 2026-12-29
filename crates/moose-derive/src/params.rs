//! `#[derive(Params)]`.

use crate::fields::{
    CollectedFields, IdScheme, MeterField, MidiBindKind, NestedField, ParamField, ParamKind,
    ParamsStructAttrs, PersistField, SkipField, collect_fields, name_hash_id,
    parse_params_struct_attrs,
};
use crate::tokens::{gen_field_constructor, gen_param_hints_literal, gen_param_info_literal};

use moose_params::METER_ID_BASE;
use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use std::collections::{HashMap, HashSet};
use syn::ext::IdentExt;
use syn::{Data, DeriveInput, Fields};

// Compile-time proc-macro only (never runs in a plugin binary or DAW thread).
pub(crate) fn derive_params(input: TokenStream) -> TokenStream {
    let ast: DeriveInput = syn::parse(input).expect("Failed to parse input for Params derive");
    derive_params_tokens(&ast).into()
}

pub(crate) fn derive_params_tokens(ast: &DeriveInput) -> TokenStream2 {
    match derive_params_impl(ast) {
        Ok(tokens) => tokens,
        Err(err) => err.to_compile_error(),
    }
}

/// Assign automatic param and meter IDs per the struct's [`IdScheme`].
fn assign_ids(collected: &mut CollectedFields, scheme: IdScheme) {
    match scheme {
        IdScheme::Ordinal => {
            let explicit_ids: HashSet<u32> =
                collected.params.iter().filter_map(|f| f.attrs.id).collect();
            let mut next_auto = 0u32;
            for f in &mut collected.params {
                if f.attrs.id.is_none() {
                    while explicit_ids.contains(&next_auto) {
                        next_auto += 1;
                    }
                    f.attrs.id = Some(next_auto);
                    next_auto += 1;
                }
            }
        }
        IdScheme::Hash => {
            // Hash the field path (not the `name =` display string). Collisions
            // are caught by the duplicate-ID check below.
            for f in &mut collected.params {
                if f.attrs.id.is_none() {
                    f.attrs.id = Some(name_hash_id(&f.path()));
                }
            }
        }
    }

    // Meters live outside the signed-positive 31-bit host parameter domain.
    for (next_meter, m) in (METER_ID_BASE..).zip(collected.meters.iter_mut()) {
        m.id = Some(next_meter);
    }
}

/// Assign automatic param/meter IDs and run all compile-time uniqueness and
/// range checks on the collected struct fields.
fn assign_and_validate(
    ast: &DeriveInput,
    collected: &mut CollectedFields,
    scheme: IdScheme,
) -> syn::Result<()> {
    assign_ids(collected, scheme);

    // Validate param/meter IDs: host-safe 31-bit domain and no duplicates.
    let mut seen_ids = HashSet::new();
    for f in &collected.params {
        if let Some(id) = f.attrs.id {
            if id >= METER_ID_BASE {
                return Err(syn::Error::new_spanned(
                    ast,
                    format!(
                        "Parameter ID {id} is outside the host-safe 31-bit range. \
                         Param IDs must be <= {}.",
                        ::moose_params::PARAM_ID_MAX
                    ),
                ));
            }
            if !seen_ids.insert(id) {
                return Err(syn::Error::new_spanned(
                    ast,
                    format!("Duplicate parameter ID: {id}"),
                ));
            }
        }
    }
    for m in &collected.meters {
        if let Some(id) = m.id
            && !seen_ids.insert(id)
        {
            return Err(syn::Error::new_spanned(
                ast,
                format!("Meter ID {id} collides with a parameter ID."),
            ));
        }
    }

    // Keep existing wire IDs: sparse ordinal parents must pin nested bases
    // rather than implicitly packing children into potentially occupied IDs.
    if matches!(scheme, IdScheme::Ordinal)
        && collected.nested.iter().any(|n| n.base.is_none())
        && collected
            .params
            .iter()
            .any(|f| f.id() as usize >= collected.params.len())
    {
        return Err(syn::Error::new_spanned(
            ast,
            "ordinal Params with sparse parent IDs require explicit #[nested(base = N)] bases",
        ));
    }

    // Variant conversion can fold distinct field paths to the same spelling,
    // including array elements and meters. Diagnose both original paths.
    let mut variants = HashMap::new();
    for (variant, path, ident) in collected
        .params
        .iter()
        .map(|f| (f.variant(), f.path(), &f.ident))
        .chain(
            collected
                .meters
                .iter()
                .map(|m| (snake_to_pascal(&m.ident), m.ident.to_string(), &m.ident)),
        )
    {
        if let Some(previous) = variants.insert(variant.to_string(), path.clone()) {
            return Err(syn::Error::new_spanned(
                ident,
                format!(
                    "fields `{previous}` and `{path}` generate the same ParamId variant `{variant}`"
                ),
            ));
        }
    }

    // MIDI bindings must be unambiguous on overlapping channels.
    let bound: Vec<(&str, MidiBindKind, Option<u8>)> = collected
        .params
        .iter()
        .filter_map(|f| {
            f.attrs.midi_map.map(|k| {
                (
                    f.attrs.name.as_deref().unwrap_or("<unnamed>"),
                    k,
                    f.attrs.midi_channel,
                )
            })
        })
        .collect();
    for (i, (na, ka, cha)) in bound.iter().enumerate() {
        for (nb, kb, chb) in bound.iter().skip(i + 1) {
            if ka == kb && (cha.is_none() || chb.is_none() || cha == chb) {
                return Err(syn::Error::new_spanned(
                    ast,
                    format!(
                        "conflicting MIDI binding: parameters `{na}` and `{nb}` map the \
                         same source on overlapping channels"
                    ),
                ));
            }
        }
    }

    // `#[persist]` keys and `#[nested]` field names share one keyed saved-state list.
    let mut seen_keys = HashSet::new();
    for (ident, key) in collected
        .persist
        .iter()
        .map(|p| (&p.ident, p.key.clone()))
        .chain(
            collected
                .nested
                .iter()
                .map(|n| (&n.ident, n.ident.to_string())),
        )
    {
        if !seen_keys.insert(key.clone()) {
            return Err(syn::Error::new(
                ident.span(),
                format!(
                    "duplicate persist key `{key}`: `#[persist]` keys and `#[nested]` \
                     field names share one saved-state list and must be unique"
                ),
            ));
        }
    }

    // Stable string IDs (D9) must be unique and outside nested `prefix.` namespaces.
    let keys: Vec<String> = collected
        .params
        .iter()
        .map(ParamField::string_key)
        .collect();
    let nested: Vec<String> = collected
        .nested
        .iter()
        .map(|n| n.ident.to_string())
        .collect();
    if let Some(msg) = string_key_conflict(&keys, &nested) {
        return Err(syn::Error::new_spanned(ast, msg));
    }

    Ok(())
}

/// Base/salt expression for a nested group, shared between static metadata
/// (`param_infos_static` / `param_index_static` / `param_hints_static`) and
/// runtime `offset_ids` so both paths always compute the same rebased IDs.
fn nested_base_expr(
    n: &NestedField,
    prev: &[NestedField],
    own_count: usize,
    scheme: IdScheme,
    prev_count: impl Fn(&NestedField) -> TokenStream2,
) -> TokenStream2 {
    if let Some(b) = n.base {
        return quote! { #b };
    }
    match scheme {
        IdScheme::Ordinal => {
            let counts = prev.iter().map(prev_count);
            quote! { (#own_count as u32) #(+ #counts as u32)* }
        }
        IdScheme::Hash => {
            let salt = name_hash_id(&n.ident.to_string());
            quote! { #salt }
        }
    }
}

/// Emit rebased-extend blocks for `param_infos_static` and `param_index_static`.
fn nested_rebased_extend(
    nested_fields: &[NestedField],
    nested_base_exprs: &[TokenStream2],
    target: &TokenStream2,
    method: &TokenStream2,
) -> Vec<TokenStream2> {
    nested_fields
        .iter()
        .zip(nested_base_exprs)
        .map(|(n, base_expr)| {
            let ty = &n.ty;
            quote! {
                {
                    let __base: u32 = #base_expr;
                    #target.extend(
                        <#ty as ::moose::params::Params>::#method()
                            .into_iter()
                            .map(|mut __item| {
                                __item.id = ::moose::params::rebase_nested_param_id(
                                    __item.id,
                                    __base,
                                );
                                __item
                            }),
                    );
                }
            }
        })
        .collect()
}

/// Plain-value read expression for a single parameter field, shared by
/// `get_plain` and `get_normalized`.
fn read_plain_expr(kind: ParamKind, ident: &TokenStream2) -> TokenStream2 {
    match kind {
        ParamKind::Float => quote! { self.#ident.raw_target() },
        // `i64 as f64` is precision-lossy by spec (mantissa 53 < 63);
        // no `From<i64> for f64` exists, so the cast is the idiom.
        ParamKind::Int => quote! {{
            #[allow(clippy::cast_precision_loss)]
            let v = self.#ident.value() as f64;
            v
        }},
        ParamKind::Bool => quote! { if self.#ident.value() { 1.0 } else { 0.0 } },
        // `u32 -> f64` is lossless (u32::MAX < 2^53).
        ParamKind::Enum => quote! { f64::from(self.#ident.index()) },
        ParamKind::ValueList => quote! { self.#ident.get_plain() },
    }
}

/// Plain-value write expression for a single parameter field, shared by
/// `set_plain` and `set_normalized`.
fn write_plain_expr(kind: ParamKind, ident: &TokenStream2, plain: &TokenStream2) -> TokenStream2 {
    match kind {
        ParamKind::Float => quote! { self.#ident.set_value(#plain) },
        ParamKind::Bool => quote! { self.#ident.set_value(#plain > 0.5) },
        ParamKind::Int => quote! { self.#ident.set_value(#plain.round() as i64) },
        ParamKind::Enum => quote! { self.#ident.set_index(#plain.round() as u32) },
        ParamKind::ValueList => quote! { self.#ident.set_plain(#plain) },
    }
}

/// Display-formatting expression for `value: f64`, shared by `format_value`
/// and `parse_value` so text entry always matches display formatting.
fn format_value_expr(f: &ParamField, ident: &TokenStream2) -> TokenStream2 {
    if let Some(ref fmt_fn) = f.attrs.format_fn {
        let fmt_ident = syn::Ident::new(fmt_fn, f.ident.span());
        return quote! { self.#fmt_ident(value) };
    }
    match f.kind {
        ParamKind::Bool => {
            quote! { if value > 0.5 { "On".to_string() } else { "Off".to_string() } }
        }
        ParamKind::Enum => {
            let enum_ty = f
                .enum_type
                .as_ref()
                .expect("ParamKind::Enum field must have enum_type populated");
            quote! { ::moose::params::EnumParam::<#enum_ty>::format_by_index(value) }
        }
        ParamKind::ValueList => quote! { self.#ident.format_value(value) },
        _ => quote! { ::moose::params::format_param_value(self.#ident.static_info(), value) },
    }
}

/// `_ =>` fallthrough for dense-index lookups (`*_by_index`).
/// Checks own-count subtraction, finds the first containing nested child,
/// breaks on child miss, and falls back to the ID-based lookup.
fn nested_by_index_fallthrough(
    own_count: usize,
    nested_idents: &[&syn::Ident],
    on_hit: impl Fn(&syn::Ident) -> TokenStream2,
    fallback: &TokenStream2,
) -> TokenStream2 {
    if nested_idents.is_empty() {
        return quote! { _ => #fallback, };
    }
    let steps = nested_idents.iter().map(|child| {
        let hit = on_hit(child);
        quote! {
            let __n = self.#child.count();
            if __rel < __n {
                #hit
                break 'nested;
            }
            __rel -= __n;
        }
    });
    quote! {
        _ => {
            if let Some(mut __rel) = index.checked_sub(#own_count) {
                'nested: {
                    #(#steps)*
                }
            }
            #fallback
        }
    }
}

/// `_ =>` fallthrough for `Option`-returning ID lookups across nested children,
/// optionally ending with a projection fallback instead of `None`.
fn nested_opt_fallthrough(
    nested_idents: &[&syn::Ident],
    call: impl Fn(&syn::Ident) -> TokenStream2,
    tail: Option<TokenStream2>,
) -> TokenStream2 {
    let tail = tail.unwrap_or_else(|| quote! { None });
    let steps = nested_idents.iter().map(|child| {
        let expr = call(child);
        quote! { if let Some(__v) = #expr { return Some(__v); } }
    });
    quote! {
        _ => {
            #(#steps)*
            #tail
        }
    }
}

/// `_ =>` fallthrough for `()`-returning ID setters across nested children,
/// optionally guarded by a projection setter checked first.
fn nested_void_fallthrough(
    nested_idents: &[&syn::Ident],
    call: impl Fn(&syn::Ident) -> TokenStream2,
    projection_guard: Option<TokenStream2>,
) -> TokenStream2 {
    let steps = nested_idents.iter().map(|child| {
        let expr = call(child);
        quote! { #expr; }
    });
    if let Some(guard) = projection_guard {
        quote! {
            _ => {
                if #guard.is_none() {
                    #(#steps)*
                }
            }
        }
    } else {
        quote! {
            _ => {
                #(#steps)*
            }
        }
    }
}

/// Emit a trait method that delegates to a struct-level hook if declared, or
/// otherwise queries nested children in order (returning `None` / using trait
/// default when neither hook nor nested children exist).
fn delegate_or_nested_opt(
    hook: Option<&syn::Ident>,
    nested_idents: &[&syn::Ident],
    method: &TokenStream2,
    ret_ty: &TokenStream2,
) -> Option<TokenStream2> {
    match hook {
        Some(m) => Some(quote! {
            fn #method(&self, id: u32) -> #ret_ty {
                self.#m(id)
            }
        }),
        None if !nested_idents.is_empty() => Some(quote! {
            fn #method(&self, id: u32) -> #ret_ty {
                #(if let Some(__v) = ::moose::params::Params::#method(&self.#nested_idents, id) {
                    return Some(__v);
                })*
                None
            }
        }),
        None => None,
    }
}

fn gen_param_hints_impl(
    param_fields: &[ParamField],
    nested_fields: &[NestedField],
    nested_idents: &[&syn::Ident],
    nested_base_exprs: &[TokenStream2],
) -> TokenStream2 {
    let (own_hint_arms, own_static_arms): (Vec<_>, Vec<_>) = param_fields
        .iter()
        .filter_map(|f| {
            let hints = gen_param_hints_literal(f)?;
            let ident = f.access();
            let id = f.id();
            Some((
                quote! { x if x == self.#ident.id() => #hints, },
                quote! { #id => #hints, },
            ))
        })
        .unzip();

    if own_hint_arms.is_empty() && nested_fields.is_empty() {
        return quote! {};
    }

    let static_fallthrough = if nested_fields.is_empty() {
        quote! { _ => ::moose::params::ParamHints::DEFAULT, }
    } else {
        let nested_hint_collectors = nested_fields.iter().zip(nested_base_exprs).map(|(n, base_expr)| {
            let ty = &n.ty;
            quote! {
                {
                    let __base: u32 = #base_expr;
                    for __info in <#ty as ::moose::params::Params>::param_infos_static() {
                        let __h = <#ty as ::moose::params::Params>::param_hints_static(__info.id);
                        if !__h.is_default() {
                            let __rebased = ::moose::params::rebase_nested_param_id(
                                __info.id,
                                __base,
                            );
                            out.push((__rebased, __h));
                        }
                    }
                }
            }
        });
        quote! {
            _ => {
                static NESTED_HINTS: ::std::sync::LazyLock<
                    Vec<(u32, ::moose::params::ParamHints)>,
                > = ::std::sync::LazyLock::new(|| {
                    let mut out = Vec::new();
                    #(#nested_hint_collectors)*
                    out.sort_unstable_by_key(|(k, _)| *k);
                    out
                });
                NESTED_HINTS
                    .binary_search_by_key(&id, |(k, _)| *k)
                    .map_or(::moose::params::ParamHints::DEFAULT, |idx| NESTED_HINTS[idx].1)
            }
        }
    };

    quote! {
        fn param_hints(&self, id: u32) -> ::moose::params::ParamHints {
            match id {
                #(#own_hint_arms)*
                _ => {
                    #(
                        let __h = ::moose::params::Params::param_hints(&self.#nested_idents, id);
                        if !__h.is_default() {
                            return __h;
                        }
                    )*
                    ::moose::params::ParamHints::DEFAULT
                }
            }
        }

        fn param_hints_static(id: u32) -> ::moose::params::ParamHints
        where
            Self: ::std::marker::Sized,
        {
            match id {
                #(#own_static_arms)*
                #static_fallthrough
            }
        }
    }
}

fn gen_heap_init_new(
    struct_name: &syn::Ident,
    collected: &CollectedFields,
    param_field_inits: &[(&syn::Ident, TokenStream2)],
    info_table: &TokenStream2,
    post_init: &TokenStream2,
) -> TokenStream2 {
    let crate_path = quote! { ::moose::core::heap_init };
    let mut write_stmts = Vec::new();
    let mut disarm_stmts = Vec::new();
    let mut push_guard = |ident: &syn::Ident, init_expr: &TokenStream2| {
        let guard = format_ident!("__moose_param_guard_{}", write_stmts.len());
        let (init, disarm) = crate::heap_init::guarded_field_write(
            &crate_path,
            &[],
            &guard,
            &quote! { #ident },
            init_expr,
        );
        write_stmts.push(init);
        disarm_stmts.push(disarm);
    };
    for (ident, expr) in param_field_inits {
        push_guard(ident, &quote! { ::core::ptr::write(__field_ptr, #expr); });
    }
    for n in &collected.nested {
        push_guard(
            &n.ident,
            &crate::heap_init::auto_init_expr(&crate_path, &n.ty),
        );
    }
    for m in &collected.meters {
        let id = m.id();
        push_guard(
            &m.ident,
            &quote! { ::core::ptr::write(__field_ptr, ::moose::params::MeterSlot { id: #id }); },
        );
    }
    for SkipField { ident, ty } in &collected.skipped {
        push_guard(ident, &crate::heap_init::auto_init_expr(&crate_path, ty));
    }

    quote! {
        #[allow(
            unsafe_code,
            clippy::undocumented_unsafe_blocks,
            clippy::large_stack_frames,
            clippy::large_stack_arrays
        )]
        impl ::moose::core::heap_init::HeapInit for #struct_name {
            unsafe fn heap_init_in_place(__dst: *mut Self) {
                #info_table
                #[allow(unused_unsafe)]
                unsafe {
                    #(#write_stmts)*
                    #(#disarm_stmts)*
                    let me = &mut *__dst;
                    #post_init
                }
            }
        }

        impl #struct_name {
            #[allow(clippy::large_stack_frames)]
            pub fn new() -> Self {
                *<Self as ::moose::core::heap_init::HeapInit>::heap_init()
            }
        }
    }
}

fn gen_new_impl(
    struct_name: &syn::Ident,
    collected: &CollectedFields,
    scheme: IdScheme,
    heap_init: bool,
) -> TokenStream2 {
    let own_count = collected.params.len();

    // Group array elements consecutively once so both stack and heap_init paths
    // emit identical per-field constructors.
    let mut param_field_inits: Vec<(&syn::Ident, TokenStream2)> = Vec::new();
    let mut slot = 0;
    while let Some(f) = collected.params.get(slot) {
        let ident = &f.ident;
        if f.index.is_some() {
            let elements: Vec<_> = (slot..)
                .zip(&collected.params[slot..])
                .take_while(|(_, e)| e.ident == *ident && e.index.is_some())
                .map(|(s, e)| gen_field_constructor(e, s))
                .collect();
            slot += elements.len();
            param_field_inits.push((ident, quote! { [#(#elements),*] }));
        } else {
            param_field_inits.push((ident, gen_field_constructor(f, slot)));
            slot += 1;
        }
    }

    // One shared metadata table per struct type: every instance (including
    // reused `#[nested]` slots) borrows its `ParamInfo` from here and carries
    // only its own rebased id.
    let info_table = if collected.params.is_empty() {
        quote! {}
    } else {
        let table_len = collected.params.len();
        let literals = collected.params.iter().map(|f| {
            gen_param_info_literal(f).unwrap_or_else(|| {
                let msg = format!("invalid `#[param]` attributes on field `{}`", f.ident);
                quote! { compile_error!(#msg) }
            })
        });
        quote! {
            static __MOOSE_PARAM_INFOS: ::std::sync::LazyLock<
                [::moose::params::ParamInfo; #table_len],
            > = ::std::sync::LazyLock::new(|| [#(#literals),*]);
        }
    };

    // Rebase each nested group by its base after construction, then wire the
    // shared edit epoch and assert no cross-nested ID collisions.
    let offset_stmts = collected.nested.iter().enumerate().map(|(i, n)| {
        let ident = &n.ident;
        let base_expr = nested_base_expr(n, &collected.nested[..i], own_count, scheme, |p| {
            let pid = &p.ident;
            quote! { ::moose::params::Params::count(&me.#pid) }
        });
        quote! { me.#ident.offset_ids(#base_expr); }
    });
    let post_init = quote! {
        #(#offset_stmts)*
        <Self as ::moose::params::Params>::set_edit_epoch(
            me,
            ::std::sync::Arc::new(::std::sync::atomic::AtomicU64::new(0)),
        );
        // The per-struct compile-time ID check can't see across nested types;
        // surface any rebased collision as a construction panic.
        <Self as ::moose::params::Params>::assert_no_id_collisions(me);
    };

    let ctor_impl = if heap_init {
        gen_heap_init_new(
            struct_name,
            collected,
            &param_field_inits,
            &info_table,
            &post_init,
        )
    } else {
        let param_inits = param_field_inits
            .iter()
            .map(|(ident, expr)| quote! { #ident: #expr });
        let default_inits = collected
            .nested
            .iter()
            .map(|n| &n.ident)
            .chain(collected.skipped.iter().map(|s| &s.ident))
            .map(|ident| quote! { #ident: ::core::default::Default::default() });
        let meter_inits = collected.meters.iter().map(|m| {
            let ident = &m.ident;
            let id = m.id();
            quote! { #ident: ::moose::params::MeterSlot { id: #id } }
        });
        quote! {
            impl #struct_name {
                pub fn new() -> Self {
                    #info_table
                    let mut me = Self {
                        #(#param_inits,)*
                        #(#default_inits,)*
                        #(#meter_inits,)*
                    };
                    {
                        let me = &mut me;
                        #post_init
                    }
                    me
                }
            }
        }
    };
    let default_allow = heap_init.then(|| quote! { #[allow(clippy::large_stack_frames)] });

    quote! {
        #ctor_impl

        impl Default for #struct_name {
            #default_allow
            fn default() -> Self {
                Self::new()
            }
        }
    }
}

fn gen_param_id_enum(
    struct_name: &syn::Ident,
    param_fields: &[ParamField],
    meter_fields: &[MeterField],
) -> TokenStream2 {
    if param_fields.is_empty() && meter_fields.is_empty() {
        return quote! {};
    }
    let enum_name = syn::Ident::new(
        &format!("{}ParamId", struct_name.unraw()),
        struct_name.span(),
    );
    let (variant_idents, id_lits): (Vec<syn::Ident>, Vec<proc_macro2::Literal>) = param_fields
        .iter()
        .map(|f| (f.variant(), proc_macro2::Literal::u32_unsuffixed(f.id())))
        .chain(meter_fields.iter().map(|m| {
            (
                snake_to_pascal(&m.ident),
                proc_macro2::Literal::u32_unsuffixed(m.id()),
            )
        }))
        .unzip();
    let param_index =
        crate::param_enum::param_index_impl(&enum_name, &variant_idents.iter().collect::<Vec<_>>());

    quote! {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u32)]
        pub enum #enum_name {
            #(#variant_idents = #id_lits,)*
        }

        impl #enum_name {
            pub const fn as_u32(self) -> u32 {
                self as u32
            }

            pub fn from_u32(id: u32) -> Option<Self> {
                match id {
                    #(#id_lits => Some(#enum_name::#variant_idents),)*
                    _ => None,
                }
            }
        }

        impl From<#enum_name> for u32 {
            fn from(id: #enum_name) -> u32 {
                id as u32
            }
        }
        #param_index
    }
}

/// Generate `serialize_persist` and `load_persist` for keyed persisted fields
/// and nested stores.
fn gen_persist_io(
    persist_fields: &[PersistField],
    nested_idents: &[&syn::Ident],
    struct_attrs: &ParamsStructAttrs,
    pre_save: Option<&TokenStream2>,
    persist_count: u32,
) -> TokenStream2 {
    let post_load = struct_attrs
        .post_load
        .as_ref()
        .map(|m| quote! { self.#m(); });
    let has_validator =
        struct_attrs.validate_persist.is_some() || struct_attrs.validate_persist_detail.is_some();
    if persist_fields.is_empty() && nested_idents.is_empty() {
        let save = pre_save.map(|pre| {
            quote! {
                fn serialize_persist(&self) -> ::std::vec::Vec<u8> {
                    #pre
                    ::std::vec::Vec::new()
                }
            }
        });
        let load = (post_load.is_some() || has_validator).then(|| {
            quote! {
                fn load_persist(&self, __data: &[u8]) {
                    if <Self as ::moose::params::Params>::validate_persist_detail(__data).is_err() {
                        return;
                    }
                    #post_load
                }
            }
        });
        return quote! { #save #load };
    }

    // Keyed self-delimiting blob: `[u32 count]`, then per entry
    // `[String key][u32 len][bytes]`. Own `#[persist]` fields and `#[nested]`
    // sub-params share one list.
    let persist_write_stmts = persist_fields
        .iter()
        .map(|p| {
            let ident = &p.ident;
            (
                p.key.clone(),
                quote! {
                    ::moose::core::custom_state::PersistField::persist_write(&self.#ident, &mut __buf);
                },
            )
        })
        .chain(nested_idents.iter().map(|ident| {
            (
                ident.to_string(),
                quote! { __buf.extend_from_slice(&self.#ident.serialize_persist()); },
            )
        }))
        .map(|(key, write)| {
            quote! {
                <::std::string::String as ::moose::core::custom_state::StateField>::write_field(
                    &#key.to_string(), &mut __buf,
                );
                let __start = __buf.len();
                __buf.extend_from_slice(&0u32.to_le_bytes());
                #write
                #[allow(clippy::cast_possible_truncation)]
                let __len = (__buf.len() - __start - 4) as u32;
                __buf[__start..__start + 4].copy_from_slice(&__len.to_le_bytes());
            }
        });

    let missing_entries: Vec<(&syn::Ident, syn::Ident)> = persist_fields
        .iter()
        .filter(|p| p.missing)
        .map(|p| {
            (
                &p.ident,
                syn::Ident::new(&format!("__seen_{}", p.ident.unraw()), p.ident.span()),
            )
        })
        .collect();
    let persist_read_arms = persist_fields
        .iter()
        .map(|p| {
            let ident = &p.ident;
            let key = &p.key;
            let mark = p.missing.then(|| {
                let seen = syn::Ident::new(&format!("__seen_{}", ident.unraw()), ident.span());
                quote! { #seen = true; }
            });
            quote! {
                #key => {
                    #mark
                    ::moose::core::custom_state::PersistField::persist_read(
                        &self.#ident,
                        &mut ::moose::core::custom_state::StateCursor::new(__value),
                    );
                }
            }
        })
        .chain(nested_idents.iter().map(|ident| {
            let key = ident.to_string();
            quote! { #key => self.#ident.load_persist(__value), }
        }));

    let persist_missing_seen = missing_entries.iter().map(|(_, seen)| seen);
    let persist_missing_stmts = missing_entries.iter().map(|(ident, seen)| {
        quote! {
            if !__data.is_empty() && !#seen {
                ::moose::core::custom_state::PersistField::persist_read(
                    &self.#ident,
                    &mut ::moose::core::custom_state::StateCursor::new(&[]),
                );
            }
        }
    });

    quote! {
        fn serialize_persist(&self) -> ::std::vec::Vec<u8> {
            #pre_save
            let mut __buf: ::std::vec::Vec<u8> = ::std::vec::Vec::new();
            <u32 as ::moose::core::custom_state::StateField>::write_field(&#persist_count, &mut __buf);
            #(#persist_write_stmts)*
            __buf
        }

        fn load_persist(&self, __data: &[u8]) {
            if <Self as ::moose::params::Params>::validate_persist_detail(__data).is_err() { return; }
            #(let mut #persist_missing_seen = false;)*
            // Early exits on a truncated blob still run the
            // missing-field migrations and `post_load` below.
            '__read: {
                let mut __cursor = ::moose::core::custom_state::StateCursor::new(__data);
                let ::core::option::Option::Some(__count) =
                    <u32 as ::moose::core::custom_state::StateField>::read_field(&mut __cursor)
                else {
                    break '__read;
                };
                for _ in 0..__count {
                    let ::core::option::Option::Some(__key) =
                        <::std::string::String as ::moose::core::custom_state::StateField>::read_field(&mut __cursor)
                    else {
                        break '__read;
                    };
                    let ::core::option::Option::Some(__len_bytes) = __cursor.read_bytes(4) else {
                        break '__read;
                    };
                    let __len = u32::from_le_bytes(
                        __len_bytes.try_into().expect("read_bytes(4) yields 4 bytes"),
                    ) as usize;
                    let ::core::option::Option::Some(__value) = __cursor.read_bytes(__len) else {
                        break '__read;
                    };
                    match __key.as_str() {
                        #(#persist_read_arms)*
                        _ => {}
                    }
                }
            }
            #(#persist_missing_stmts)*
            #post_load
        }
    }
}

/// Generate `serialize_persist`, `load_persist`, `visit_persist_fingerprints`,
/// `set_persist_change_signal`, and `prepare_persist_write`.
fn gen_persist_methods(
    persist_fields: &[PersistField],
    nested_idents: &[&syn::Ident],
    struct_attrs: &ParamsStructAttrs,
    pre_save: Option<&TokenStream2>,
) -> TokenStream2 {
    #[allow(clippy::cast_possible_truncation)]
    let persist_count = (persist_fields.len() + nested_idents.len()) as u32;
    let persist_io = gen_persist_io(
        persist_fields,
        nested_idents,
        struct_attrs,
        pre_save,
        persist_count,
    );

    let persist_fingerprint_stmts = persist_fields.iter().map(|p| {
        let ident = &p.ident;
        let key = &p.key;
        quote! {
            __visitor.begin_field(#key);
            if let Some(__fingerprint) =
                ::moose::core::custom_state::PersistField::persist_fingerprint(&self.#ident)
            {
                __visitor.fingerprint(__fingerprint);
            } else {
                let mut __bytes = ::std::vec::Vec::new();
                ::moose::core::custom_state::PersistField::persist_write(&self.#ident, &mut __bytes);
                __visitor.serialized(&__bytes);
            }
            __visitor.end_field();
        }
    });
    let nested_fingerprint_stmts = nested_idents.iter().map(|ident| {
        let key = ident.to_string();
        quote! {
            __visitor.begin_field(#key);
            ::moose::params::Params::visit_persist_fingerprints(&self.#ident, __visitor);
            __visitor.end_field();
        }
    });

    let persist_signal_fields = persist_fields.iter().map(|p| {
        let ident = &p.ident;
        quote! {
            ::moose::core::custom_state::PersistField::set_persist_change_signal(
                &self.#ident, __signal.clone());
        }
    });
    let persist_changed_impl = struct_attrs.persist_changed.as_ref().map(|method| {
        quote! {
            fn wants_persist_notifications(&self) -> bool { true }
            fn take_persist_change(&self) -> Option<(u32, f64)> { self.#method() }
        }
    });

    let prepare_write_fields = persist_fields.iter().map(|p| {
        let ident = &p.ident;
        let key = &p.key;
        quote! {
            __fields.push((#key,
                ::moose::core::custom_state::PersistField::prepare_persist_write(&self.#ident)?));
        }
    });
    let prepare_write_nested = nested_idents.iter().map(|ident| {
        let key = ident.to_string();
        quote! {
            __fields.push((#key,
                ::moose::params::Params::prepare_persist_write(&self.#ident)?));
        }
    });
    let prepare_write_body = if persist_count == 0 {
        // A store without fields has historically serialized no count word.
        quote! { Ok(Box::new(::std::vec::Vec::<u8>::new())) }
    } else {
        quote! {
            let mut __fields: ::std::vec::Vec<(&'static str,
                Box<dyn ::moose::params::PreparedPersistWrite>)> = ::std::vec::Vec::new();
            #(#prepare_write_fields)*
            #(#prepare_write_nested)*
            Ok(Box::new(::moose::params::KeyedPersistWrite::new(__fields)?))
        }
    };

    quote! {
        #persist_io

        fn visit_persist_fingerprints(
            &self,
            __visitor: &mut dyn ::moose::params::PersistFingerprintVisitor,
        ) {
            #pre_save
            #(#persist_fingerprint_stmts)*
            #(#nested_fingerprint_stmts)*
        }

        fn set_persist_change_signal(
            &self, __signal: ::std::sync::Weak<::moose::params::PersistChangeSignal>,
        ) {
            #(#persist_signal_fields)*
            #(::moose::params::Params::set_persist_change_signal(
                &self.#nested_idents, __signal.clone());)*
        }
        #persist_changed_impl

        fn prepare_persist_write(&self)
            -> ::std::io::Result<Box<dyn ::moose::params::PreparedPersistWrite>>
        {
            #pre_save
            #prepare_write_body
        }
    }
}

fn gen_info_methods(
    struct_name: &syn::Ident,
    struct_attrs: &ParamsStructAttrs,
    collected: &CollectedFields,
    nested_idents: &[&syn::Ident],
) -> TokenStream2 {
    let param_fields = &collected.params;
    let nested_fields = &collected.nested;
    let own_count = param_fields.len();
    let scheme = struct_attrs.id_scheme;
    let own_infos: Vec<TokenStream2> = param_fields
        .iter()
        .map(|f| {
            let ident = f.access();
            if f.kind == ParamKind::ValueList {
                quote! { self.#ident.current_info() }
            } else {
                quote! { self.#ident.info() }
            }
        })
        .collect();
    let proj_append_infos = struct_attrs.projection.as_ref().map(|provider| {
        quote! { ::moose::params::append_projected_infos::<Self, #provider>(&mut infos); }
    });
    let proj_append_into = struct_attrs.projection.as_ref().map(|provider| {
        quote! { ::moose::params::append_projected_infos::<Self, #provider>(into); }
    });
    let infos_expr = if nested_fields.is_empty() && struct_attrs.projection.is_none() {
        quote! { vec![#(#own_infos),*] }
    } else {
        quote! {
            let mut infos = vec![#(#own_infos),*];
            #(self.#nested_idents.append_param_infos(&mut infos);)*
            #proj_append_infos
            infos
        }
    };
    let append_infos_impl = if nested_fields.is_empty() && struct_attrs.projection.is_none() {
        quote! {}
    } else {
        quote! {
            fn append_param_infos(&self, into: &mut Vec<::moose::params::ParamInfo>) {
                #(into.push(#own_infos);)*
                #(self.#nested_idents.append_param_infos(into);)*
                #proj_append_into
            }
        }
    };

    // --- param_infos_static / param_hints / param_index_static ---
    let own_info_literals: Vec<TokenStream2> = param_fields
        .iter()
        .filter_map(gen_param_info_literal)
        .collect();
    let nested_base_exprs: Vec<TokenStream2> = nested_fields
        .iter()
        .enumerate()
        .map(|(i, n)| {
            nested_base_expr(n, &nested_fields[..i], own_count, scheme, |p| {
                let ty = &p.ty;
                quote! { <#ty as ::moose::params::Params>::param_infos_static().len() }
            })
        })
        .collect();
    let nested_static_calls = nested_rebased_extend(
        nested_fields,
        &nested_base_exprs,
        &quote! { infos },
        &quote! { param_infos_static },
    );
    let proj_append_static = struct_attrs.projection.as_ref().map(|provider| {
        quote! { ::moose::params::append_projected_infos::<#struct_name, #provider>(&mut infos); }
    });
    let static_infos_body = if nested_fields.is_empty() && struct_attrs.projection.is_none() {
        quote! { vec![#(#own_info_literals),*] }
    } else {
        quote! {
            {
                let mut infos: Vec<::moose::params::ParamInfo> = vec![#(#own_info_literals),*];
                #(#nested_static_calls)*
                #proj_append_static
                infos
            }
        }
    };
    let param_hints_impl = gen_param_hints_impl(
        param_fields,
        nested_fields,
        nested_idents,
        &nested_base_exprs,
    );

    let own_index_rows = param_fields.iter().map(|p| {
        let id = p.id();
        let field = p.path();
        let name = p.attrs.name.clone().unwrap_or_else(|| p.path());
        let unit = p.attrs.unit.clone().unwrap_or_default();
        quote! {
            ::moose::params::ParamIndexRow { id: #id, field: #field, name: #name, unit: #unit }
        }
    });
    let nested_index_calls = nested_rebased_extend(
        nested_fields,
        &nested_base_exprs,
        &quote! { rows },
        &quote! { param_index_static },
    );

    quote! {
        fn param_infos(&self) -> Vec<::moose::params::ParamInfo> {
            #infos_expr
        }

        #append_infos_impl

        fn param_infos_static() -> Vec<::moose::params::ParamInfo>
        where
            Self: ::std::marker::Sized,
        {
            static INFOS: ::std::sync::LazyLock<Vec<::moose::params::ParamInfo>> =
                ::std::sync::LazyLock::new(|| #static_infos_body);
            INFOS.clone()
        }
        #param_hints_impl

        fn param_index_static() -> Vec<::moose::params::ParamIndexRow>
        where
            Self: ::std::marker::Sized,
        {
            #[allow(unused_mut)]
            let mut rows: Vec<::moose::params::ParamIndexRow> = vec![#(#own_index_rows),*];
            #(#nested_index_calls)*
            rows
        }
    }
}

fn gen_catalog_methods(
    struct_attrs: &ParamsStructAttrs,
    collected: &CollectedFields,
    nested_idents: &[&syn::Ident],
) -> TokenStream2 {
    let param_fields = &collected.params;
    let nested_fields = &collected.nested;
    let value_list_idents: Vec<TokenStream2> = param_fields
        .iter()
        .filter(|f| f.kind == ParamKind::ValueList)
        .map(ParamField::access)
        .collect();

    let presentation_impl = delegate_or_nested_opt(
        struct_attrs.presentation.as_ref(),
        nested_idents,
        &quote! { parameter_presentation },
        &quote! { ::core::option::Option<::moose::params::ParameterPresentation> },
    );
    let presentation_revision_impl = match struct_attrs.presentation_revision.as_ref() {
        Some(m) => Some(quote! {
            fn parameter_presentation_revision(&self) -> u64 { self.#m() }
        }),
        None if !nested_idents.is_empty() => Some(quote! {
            fn parameter_presentation_revision(&self) -> u64 {
                0u64 #(.wrapping_add(::moose::params::Params::parameter_presentation_revision(&self.#nested_idents)))*
            }
        }),
        None => None,
    };
    let presentation_change_impl = struct_attrs.presentation_change.as_ref().map(|m| {
        quote! { fn parameter_affects_presentation(&self, id: u32) -> bool { self.#m(id) } }
    });
    let function_impl = delegate_or_nested_opt(
        struct_attrs.function.as_ref(),
        nested_idents,
        &quote! { parameter_function },
        &quote! { Option<::moose::params::ParamFunction> },
    );

    let value_list_label_bodies: Vec<_> = param_fields
        .iter()
        .filter_map(|f| {
            let ident = f.access();
            match f.kind {
                ParamKind::ValueList => {
                    Some((ident.clone(), quote! { Some(self.#ident.labels()) }))
                }
                ParamKind::Enum => {
                    let enum_ty = f
                        .enum_type
                        .as_ref()
                        .expect("ParamKind::Enum field must have enum_type populated");
                    Some((
                        ident,
                        quote! {
                            Some(
                                <#enum_ty as ::moose::params::ParamEnum>::variant_names()
                                    .iter()
                                    .map(|s| (*s).to_owned())
                                    .collect(),
                            )
                        },
                    ))
                }
                _ => None,
            }
        })
        .collect();
    let value_list_labels_impl = if value_list_label_bodies.is_empty() && nested_idents.is_empty() {
        quote! {}
    } else {
        let arms = id_arms(&value_list_label_bodies);
        let fallthrough = nested_opt_fallthrough(
            nested_idents,
            |c| quote! { ::moose::params::Params::value_list_labels(&self.#c, id) },
            None,
        );
        quote! {
            fn value_list_labels(&self, id: u32) -> Option<Vec<String>> {
                match id {
                    #(#arms)*
                    #fallthrough
                }
            }
        }
    };

    let live_param_range_impl = if value_list_idents.is_empty() && nested_idents.is_empty() {
        quote! {}
    } else {
        let fallthrough = nested_opt_fallthrough(
            nested_idents,
            |c| quote! { ::moose::params::Params::live_param_range(&self.#c, id) },
            None,
        );
        quote! {
            fn live_param_range(&self, id: u32) -> Option<::moose::params::ParamRange> {
                match id {
                    #(x if x == self.#value_list_idents.id() => Some(self.#value_list_idents.current_range()),)*
                    #fallthrough
                }
            }
        }
    };

    let own_string_id_pushes = param_fields.iter().map(|f| {
        let ident = f.access();
        let key = f.string_key();
        quote! { __out.push((self.#ident.id(), #key.to_owned())); }
    });
    let nested_string_id_pushes = nested_fields.iter().map(|n| {
        let ident = &n.ident;
        let prefix = n.ident.to_string();
        quote! {
            for (__id, __sub) in ::moose::params::Params::param_string_ids(&self.#ident) {
                __out.push((__id, format!("{}.{}", #prefix, __sub)));
            }
        }
    });

    quote! {
        #presentation_impl
        #presentation_revision_impl
        #presentation_change_impl
        #function_impl

        fn param_string_ids(&self) -> Vec<(u32, String)> {
            #[allow(unused_mut)]
            let mut __out = Vec::new();
            #(#own_string_id_pushes)*
            #(#nested_string_id_pushes)*
            __out
        }

        #value_list_labels_impl
        #live_param_range_impl

        fn set_catalog_signal(&self, __signal: ::std::sync::Weak<::moose::params::CatalogSignal>) {
            #(self.#value_list_idents.set_catalog_signal(__signal.clone());)*
            #(::moose::params::Params::set_catalog_signal(&self.#nested_idents, __signal.clone());)*
            let _ = __signal;
        }

        fn take_catalog_changes(&self) -> ::moose::params::CatalogChanges {
            #[allow(unused_mut)]
            let mut __changes = ::moose::params::CatalogChanges::default();
            #(__changes.merge(self.#value_list_idents.take_catalog_changes());)*
            #(__changes.merge(::moose::params::Params::take_catalog_changes(&self.#nested_idents));)*
            __changes
        }
    }
}

fn gen_state_hooks(struct_attrs: &ParamsStructAttrs) -> TokenStream2 {
    let validate_impl = struct_attrs.validate_persist.as_ref().map(|m| {
        quote! { fn validate_persist(data: &[u8]) -> bool where Self: Sized { Self::#m(data) } }
    });
    let validate_detail_impl = struct_attrs.validate_persist_detail.as_ref().map(|m| {
        quote! {
            fn validate_persist_detail(
                data: &[u8],
            ) -> ::core::result::Result<(), ::std::borrow::Cow<'static, str>>
            where
                Self: Sized,
            {
                Self::#m(data).map_err(::std::borrow::Cow::from)
            }

            fn validate_persist(data: &[u8]) -> bool
            where
                Self: Sized,
            {
                <Self as ::moose::params::Params>::validate_persist_detail(data).is_ok()
            }
        }
    });
    let preset_fields = struct_attrs.preset_fields.as_ref().map(|m| {
        quote! {
            fn prepare_preset_fields(uuid: &str, extra: Option<&[u8]>)
                -> Result<Option<Vec<u8>>, &'static str>
            {
                Self::#m(uuid, extra).map(Some)
            }
        }
    });
    let preset_impl = struct_attrs.prepare_preset_values.as_ref().map(|m| {
        quote! {
            fn prepare_preset_values(&self, values: &mut Vec<(u32, f64)>, persist: &[u8])
                -> Result<(), &'static str>
            {
                self.#m(values, persist)
            }
        }
    });
    let restore_impl = struct_attrs.restore_state.as_ref().map(|m| {
        quote! {
            fn restore_state(&self, values: &[(u32, f64)], persist: &[u8]) {
                self.#m(values, persist);
            }
        }
    });
    let prepare_stream_impl = struct_attrs.prepare_persist_stream.as_ref().map(|m| {
        quote! {
            fn prepare_persist_stream(read: &mut dyn ::std::io::Read, len: usize)
                -> Option<::std::io::Result<(Vec<u8>, ::moose::params::PreparedPersist<Self>)>>
            {
                Self::#m(read, len)
            }
        }
    });

    quote! {
        #validate_impl
        #validate_detail_impl
        #restore_impl
        #preset_fields
        #preset_impl
        #prepare_stream_impl
    }
}

fn gen_projection_methods(struct_name: &syn::Ident, api: &TokenStream2) -> TokenStream2 {
    quote! {
        fn param_catalog(&self) -> ::std::sync::Arc<::moose::params::ParamCatalog> {
            static CATALOG: ::std::sync::LazyLock<::std::sync::Arc<::moose::params::ParamCatalog>> =
                ::std::sync::LazyLock::new(|| ::std::sync::Arc::new(::moose::params::ParamCatalog::new(
                    <#struct_name as ::moose::params::Params>::param_infos_static())));
            ::std::sync::Arc::clone(&CATALOG)
        }
        fn set_normalized_returning_plain(&self, id: u32, value: f64) -> f64 {
            if let Some(result) = #api::set_normalized(self, id, value) { return result.plain; }
            <Self as ::moose::params::Params>::set_normalized(self, id, value);
            <Self as ::moose::params::Params>::get_plain(self, id).unwrap_or(0.0)
        }
        fn set_normalized_returning_normalized(&self, id: u32, value: f64) -> f64 {
            if let Some(result) = #api::set_normalized(self, id, value) { return result.normalized; }
            <Self as ::moose::params::Params>::set_normalized(self, id, value);
            <Self as ::moose::params::Params>::get_normalized(self, id).unwrap_or(0.0)
        }
    }
}

fn param_bodies(
    fields: &[ParamField],
    body: impl Fn(&ParamField, &TokenStream2) -> TokenStream2,
) -> Vec<(TokenStream2, TokenStream2)> {
    fields
        .iter()
        .map(|f| {
            let ident = f.access();
            let tokens = body(f, &ident);
            (ident, tokens)
        })
        .collect()
}

fn gen_value_methods(
    struct_name: &syn::Ident,
    param_fields: &[ParamField],
    nested_idents: &[&syn::Ident],
    projection_api: Option<&TokenStream2>,
) -> TokenStream2 {
    let own_count = param_fields.len();
    let get_plain_bodies = param_bodies(param_fields, |f, ident| {
        let plain = read_plain_expr(f.kind, ident);
        quote! { Some(#plain) }
    });
    let get_plain_arms = id_arms(&get_plain_bodies);
    let get_plain_by_index_arms = index_arms(&get_plain_bodies);
    let get_plain_fallthrough = nested_opt_fallthrough(
        nested_idents,
        |c| quote! { self.#c.get_plain(id) },
        projection_api.map(|api| quote! { #api::get_plain(self, id) }),
    );
    let get_plain_by_index_fallthrough = nested_by_index_fallthrough(
        own_count,
        nested_idents,
        |c| quote! { if let Some(__v) = self.#c.get_plain_by_index(__rel, id) { return Some(__v); } },
        &quote! { <Self as ::moose::params::Params>::get_plain(self, id) },
    );

    let get_normalized_bodies = param_bodies(param_fields, |f, ident| {
        if f.kind == ParamKind::ValueList {
            quote! { Some(self.#ident.get_normalized()) }
        } else {
            let plain = read_plain_expr(f.kind, ident);
            quote! { Some(self.#ident.range().normalize(#plain)) }
        }
    });
    let get_normalized_arms = id_arms(&get_normalized_bodies);
    let get_normalized_fallthrough = nested_opt_fallthrough(
        nested_idents,
        |c| quote! { self.#c.get_normalized(id) },
        projection_api.map(|api| quote! { #api::get_normalized(self, id) }),
    );

    let set_plain_bodies = param_bodies(param_fields, |f, ident| {
        write_plain_expr(f.kind, ident, &quote! { value })
    });
    let set_plain_arms = id_arms(&set_plain_bodies);
    let set_plain_by_index_arms = index_arms(&set_plain_bodies);
    let set_plain_fallthrough = nested_void_fallthrough(
        nested_idents,
        |c| quote! { self.#c.set_plain(id, value) },
        projection_api.map(|api| quote! { #api::set_plain(self, id, value) }),
    );
    let set_plain_by_index_fallthrough = nested_by_index_fallthrough(
        own_count,
        nested_idents,
        |c| {
            quote! {
                if self.#c.get_plain_by_index(__rel, id).is_some() {
                    self.#c.set_plain_by_index(__rel, id, value);
                    return;
                }
            }
        },
        &quote! { <Self as ::moose::params::Params>::set_plain(self, id, value) },
    );

    let set_normalized_bodies = param_bodies(param_fields, |f, ident| {
        if f.kind == ParamKind::ValueList {
            quote! { self.#ident.set_normalized(value) }
        } else {
            let commit = write_plain_expr(f.kind, ident, &quote! { plain });
            quote! { { let plain = self.#ident.range().denormalize(value); #commit; } }
        }
    });
    let set_normalized_arms = id_arms(&set_normalized_bodies);
    let set_normalized_fallthrough = nested_void_fallthrough(
        nested_idents,
        |c| quote! { self.#c.set_normalized(id, value) },
        projection_api.map(|api| quote! { #api::set_normalized(self, id, value) }),
    );

    let projection_prefix = |method: &str| {
        projection_api.map(|api| {
            let method = syn::Ident::new(method, struct_name.span());
            quote! {
                if id > ::moose::params::AUTO_PARAM_ID_MASK {
                    if let Some(value) = #api::#method(self, id) {
                        return Some(value);
                    }
                }
            }
        })
    };
    let projection_write_prefix = |method: &str| {
        projection_api.map(|api| {
            let method = syn::Ident::new(method, struct_name.span());
            quote! {
                if id > ::moose::params::AUTO_PARAM_ID_MASK
                    && #api::#method(self, id, value).is_some()
                {
                    return;
                }
            }
        })
    };
    let projected_get_plain = projection_prefix("get_plain");
    let projected_get_normalized = projection_prefix("get_normalized");
    let projected_write_plain = projection_write_prefix("set_plain");
    let projected_write_normalized = projection_write_prefix("set_normalized");

    quote! {
        fn get_normalized(&self, id: u32) -> Option<f64> {
            #projected_get_normalized
            match id {
                #(#get_normalized_arms)*
                #get_normalized_fallthrough
            }
        }

        fn set_normalized(&self, id: u32, value: f64) {
            #projected_write_normalized
            match id {
                #(#set_normalized_arms)*
                #set_normalized_fallthrough
            }
        }

        fn get_plain(&self, id: u32) -> Option<f64> {
            #projected_get_plain
            match id {
                #(#get_plain_arms)*
                #get_plain_fallthrough
            }
        }

        fn get_plain_by_index(&self, index: usize, id: u32) -> Option<f64> {
            #projected_get_plain
            match index {
                #(#get_plain_by_index_arms)*
                #get_plain_by_index_fallthrough
            }
        }

        fn set_plain(&self, id: u32, value: f64) {
            #projected_write_plain
            match id {
                #(#set_plain_arms)*
                #set_plain_fallthrough
            }
        }

        fn set_plain_by_index(&self, index: usize, id: u32, value: f64) {
            #projected_write_plain
            match index {
                #(#set_plain_by_index_arms)*
                #set_plain_by_index_fallthrough
            }
        }
    }
}

fn gen_text_methods(
    struct_attrs: &ParamsStructAttrs,
    param_fields: &[ParamField],
    nested_idents: &[&syn::Ident],
    projection_api: Option<&TokenStream2>,
) -> TokenStream2 {
    let own_count = param_fields.len();
    let format_value_bodies = param_bodies(param_fields, |f, ident| {
        let expr = format_value_expr(f, ident);
        quote! { Some(#expr) }
    });
    let format_value_arms = id_arms(&format_value_bodies);
    let format_value_by_index_arms = index_arms(&format_value_bodies);
    let format_fallthrough = nested_opt_fallthrough(
        nested_idents,
        |c| quote! { self.#c.format_value(id, value) },
        projection_api.map(|api| quote! { #api::format_value(self, id, value) }),
    );
    let format_by_index_fallthrough = nested_by_index_fallthrough(
        own_count,
        nested_idents,
        |c| {
            quote! {
                if let Some(__s) = self.#c.format_value_by_index(__rel, id, value) {
                    return Some(__s);
                }
            }
        },
        &quote! { <Self as ::moose::params::Params>::format_value(self, id, value) },
    );

    let parse_value_bodies = param_bodies(param_fields, |f, ident| {
        if let Some(parse_fn) = f.attrs.parse_fn.as_ref() {
            let parse_ident = syn::Ident::new(parse_fn, f.ident.span());
            return quote! { self.#parse_ident(text) };
        }
        if f.kind == ParamKind::ValueList && f.attrs.format_fn.is_none() {
            return quote! { self.#ident.parse_value(text) };
        }
        let fmt_expr = format_value_expr(f, ident);
        let lenient = f.attrs.format_fn.is_none();
        let info = if f.kind == ParamKind::ValueList {
            quote! { &self.#ident.current_info() }
        } else {
            quote! { self.#ident.static_info() }
        };
        quote! {
            ::moose::params::parse_formatted_value(
                #info, text, |value: f64| #fmt_expr, #lenient,
            )
        }
    });
    let parse_value_arms = id_arms(&parse_value_bodies);
    let parse_value_by_index_arms = index_arms(&parse_value_bodies);
    let parse_by_index_fallthrough = nested_by_index_fallthrough(
        own_count,
        nested_idents,
        |c| {
            quote! {
                if let Some(__v) = self.#c.parse_value_by_index(__rel, id, text) {
                    return Some(__v);
                }
            }
        },
        &quote! { <Self as ::moose::params::Params>::parse_value(self, id, text) },
    );
    let nested_parse = nested_opt_fallthrough(
        nested_idents,
        |c| quote! { self.#c.parse_value(id, text) },
        None,
    );
    let mut parse_value_impl = quote! {
        match id {
            #(#parse_value_arms)*
            #nested_parse
        }
    };
    if let Some(api) = projection_api {
        parse_value_impl = quote! {
            (#parse_value_impl).or_else(|| #api::parse_value(self, id, text).filter(|value| value.is_finite()))
        };
    }

    let value_format_override = struct_attrs.value_format.as_ref().map(|method| {
        quote! { if let Some(text) = self.#method(id, value) { return Some(text); } }
    });
    let value_parse_override = struct_attrs.value_parse.as_ref().map(|method| {
        quote! {
            match self.#method(id, text) {
                Ok(Some(value)) => return value.is_finite().then_some(value),
                Ok(None) => {},
                Err(()) => return None,
            }
        }
    });

    quote! {
        fn format_value(&self, id: u32, value: f64) -> Option<String> {
            #value_format_override
            match id {
                #(#format_value_arms)*
                #format_fallthrough
            }
        }

        fn format_value_by_index(&self, index: usize, id: u32, value: f64) -> Option<String> {
            #value_format_override
            match index {
                #(#format_value_by_index_arms)*
                #format_by_index_fallthrough
            }
        }

        fn parse_value(&self, id: u32, text: &str) -> Option<f64> {
            #value_parse_override
            #parse_value_impl
        }

        fn parse_value_by_index(&self, index: usize, id: u32, text: &str) -> Option<f64> {
            #value_parse_override
            match index {
                #(#parse_value_by_index_arms)*
                #parse_by_index_fallthrough
            }
        }
    }
}

fn gen_modulation_methods(
    param_fields: &[ParamField],
    nested_idents: &[&syn::Ident],
) -> TokenStream2 {
    let float_idents: Vec<TokenStream2> = param_fields
        .iter()
        .filter(|f| f.kind == ParamKind::Float)
        .map(ParamField::access)
        .collect();

    quote! {
        fn set_modulation(&self, id: u32, amount: f64) {
            match id {
                #(x if x == self.#float_idents.id() => self.#float_idents.set_modulation(amount),)*
                _ => {
                    #(self.#nested_idents.set_modulation(id, amount);)*
                }
            }
        }

        fn get_modulation(&self, id: u32) -> f64 {
            match id {
                #(x if x == self.#float_idents.id() => self.#float_idents.modulation(),)*
                _ => {
                    #(
                        let nested = self.#nested_idents.get_modulation(id);
                        if nested != 0.0 {
                            return nested;
                        }
                    )*
                    0.0
                }
            }
        }

        fn clear_modulations(&self) {
            #(self.#float_idents.clear_modulation();)*
            #(self.#nested_idents.clear_modulations();)*
        }

        fn snap_smoothers(&self) {
            #(self.#float_idents.snap_smoother();)*
            #(self.#nested_idents.snap_smoothers();)*
        }

        fn set_sample_rate(&self, sample_rate: f64) {
            #(self.#float_idents.set_sample_rate(sample_rate);)*
            #(self.#nested_idents.set_sample_rate(sample_rate);)*
        }
    }
}

fn gen_snapshot_methods(
    own_param_idents: &[TokenStream2],
    nested_idents: &[&syn::Ident],
    pre_save: Option<&TokenStream2>,
) -> TokenStream2 {
    quote! {
        fn collect_values(&self) -> (Vec<u32>, Vec<f64>) {
            #pre_save
            let mut ids: Vec<u32> = vec![#(self.#own_param_idents.id()),*];
            let mut values: Vec<f64> = ids
                .iter()
                .map(|id| self.get_plain(*id).expect("id was emitted by #[derive(Params)] and so must resolve"))
                .collect();
            #({
                let (nids, nvals) = self.#nested_idents.collect_values();
                ids.extend(nids);
                values.extend(nvals);
            })*
            (ids, values)
        }

        fn restore_values(&self, values: &[(u32, f64)]) {
            for (id, value) in values {
                self.set_plain(*id, *value);
            }
        }
    }
}

fn derive_params_impl(ast: &DeriveInput) -> syn::Result<TokenStream2> {
    let struct_name = &ast.ident;
    let fields = match &ast.data {
        Data::Struct(data) => &data.fields,
        _ => {
            return Err(syn::Error::new_spanned(
                ast,
                "Params can only be derived on structs",
            ));
        }
    };

    let mut collected = collect_fields(fields)?;
    // A persistence-only subtree still needs constructor/offset and traversal
    // code. Explicit skipped fields (and an empty named store) are useful for
    // lifecycle hooks without exposing a fake host parameter.
    let empty_named = matches!(fields, Fields::Named(named) if named.named.is_empty());
    if collected.params.is_empty()
        && collected.nested.is_empty()
        && collected.meters.is_empty()
        && collected.skipped.is_empty()
        && !empty_named
    {
        return Err(syn::Error::new_spanned(
            ast,
            "Params derive: no recognized fields (FloatParam, BoolParam, IntParam, EnumParam, MeterSlot, #[nested], #[persist], or #[skip])",
        ));
    }

    let struct_attrs = parse_params_struct_attrs(&ast.attrs)?;
    let scheme = struct_attrs.id_scheme;
    assign_and_validate(ast, &mut collected, scheme)?;

    let param_fields = &collected.params;
    let nested_fields = &collected.nested;
    let meter_fields = &collected.meters;
    let own_count = param_fields.len();
    let nested_idents: Vec<&syn::Ident> = nested_fields.iter().map(|n| &n.ident).collect();
    let own_param_idents: Vec<TokenStream2> = param_fields.iter().map(ParamField::access).collect();
    let meter_idents: Vec<&syn::Ident> = meter_fields.iter().map(|m| &m.ident).collect();
    let projection_api = struct_attrs
        .projection
        .as_ref()
        .map(|provider| quote! { <#provider as ::moose::params::ParamProjection<Self>> });

    // Ordinary parameters precede nested and projected rows.
    let mut count_expr = quote! { #own_count #(+ self.#nested_idents.count())* };
    if let Some(api) = &projection_api {
        count_expr = quote! { (#count_expr) + #api::param_infos().len() };
    }

    // --- meter_ids ---
    let meter_ids_expr = if nested_fields.is_empty() {
        quote! { vec![#(self.#meter_idents.id()),*] }
    } else {
        quote! {
            let mut ids = vec![#(self.#meter_idents.id()),*];
            #(ids.extend(self.#nested_idents.meter_ids());)*
            ids
        }
    };

    // --- new() / Default / HeapInit / ParamId enum ---
    let new_impl = gen_new_impl(struct_name, &collected, scheme, struct_attrs.heap_init);
    let param_id_enum = gen_param_id_enum(struct_name, param_fields, meter_fields);
    let attr_errors: Vec<TokenStream2> = param_fields
        .iter()
        .flat_map(|f| f.attrs.errors.iter().cloned())
        .collect();

    let parameter_epoch_expr = if let Some(field) = own_param_idents.first() {
        quote! { self.#field.parameter_edit_epoch() }
    } else {
        quote! {
            #(if self.#nested_idents.count() != 0 {
                return self.#nested_idents.parameter_edit_epoch();
            })*
            0
        }
    };

    // --- Struct-level hooks & metadata ---
    let pre_save = struct_attrs
        .pre_save
        .as_ref()
        .map(|m| quote! { self.#m(); });
    let persist_methods = gen_persist_methods(
        &collected.persist,
        &nested_idents,
        &struct_attrs,
        pre_save.as_ref(),
    );
    let projected_setters = projection_api
        .as_ref()
        .map(|api| gen_projection_methods(struct_name, api));
    let new_arc_impl = struct_attrs.heap_init.then(|| {
        quote! {
            fn new_arc() -> ::std::sync::Arc<Self>
            where
                Self: Sized + Default,
            {
                <Self as ::moose::core::heap_init::HeapInit>::heap_init_arc()
            }
        }
    });

    let info_methods = gen_info_methods(struct_name, &struct_attrs, &collected, &nested_idents);
    let catalog_methods = gen_catalog_methods(&struct_attrs, &collected, &nested_idents);
    let state_hooks = gen_state_hooks(&struct_attrs);
    let value_methods = gen_value_methods(
        struct_name,
        param_fields,
        &nested_idents,
        projection_api.as_ref(),
    );
    let text_methods = gen_text_methods(
        &struct_attrs,
        param_fields,
        &nested_idents,
        projection_api.as_ref(),
    );
    let modulation_methods = gen_modulation_methods(param_fields, &nested_idents);
    let snapshot_methods =
        gen_snapshot_methods(&own_param_idents, &nested_idents, pre_save.as_ref());

    Ok(quote! {
        #(#attr_errors)*

        #new_impl

        impl #struct_name {
            #[doc(hidden)]
            pub fn offset_ids(&mut self, id_base: u32) {
                #(self.#own_param_idents.offset_id(id_base);)*
                #(self.#nested_idents.offset_ids(id_base);)*
            }
        }

        #param_id_enum

        impl ::moose::params::__private::Sealed for #struct_name {}

        impl ::moose::params::Params for #struct_name {
            #new_arc_impl
            fn parameter_edit_epoch(&self) -> u64 { #parameter_epoch_expr }
            fn set_edit_epoch(&mut self, epoch: ::std::sync::Arc<::std::sync::atomic::AtomicU64>) {
                #(self.#own_param_idents.set_edit_epoch(::std::sync::Arc::clone(&epoch));)*
                #(self.#nested_idents.set_edit_epoch(::std::sync::Arc::clone(&epoch));)*
            }
            #projected_setters

            #info_methods
            #catalog_methods
            #state_hooks
            fn count(&self) -> usize {
                #count_expr
            }

            fn meter_ids(&self) -> Vec<u32> {
                #meter_ids_expr
            }

            #value_methods
            #text_methods
            #modulation_methods
            #snapshot_methods
            #persist_methods
        }
    })
}

/// Convert a `snake_case` field name to a `PascalCase` enum variant ident.
///
/// Handles the awkward edge cases the original `split('_').map(...)` form
/// would silently produce nonsense for:
///
/// - **Raw idents** (`r#type`): the `r#` prefix is stripped via
///   `Ident::unraw()` rather than string-prefix matching, so callers
///   don't need to know whether `syn` rendered the ident raw.
/// - **Leading digit after underscore strip** (`_3band` → `"3band"`):
///   `split('_')` drops the leading `_`, leaving a fragment that can't
///   start an enum variant. The guard prepends `_` to produce
///   `"_3band"`. (Pure `r#3band` is unreachable - `Ident::new_raw`
///   rejects digit-first idents - but `_3band` is a legal Rust ident
///   and is the case the test actually exercises.)
/// - **All-non-alphanumeric** (`__`, `___`, `_`): `Ident::new("", span)` would
///   panic and single `_` is a reserved token that cannot name an enum
///   variant, so multi-underscore names are preserved verbatim (`__`, `___`)
///   and single `_` maps to `_Field`.
pub(crate) fn snake_to_pascal(ident: &syn::Ident) -> syn::Ident {
    let raw = ident.unraw().to_string();
    let mut pascal: String = raw
        .split('_')
        .filter(|w| !w.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect();
    if pascal.is_empty() {
        // `_` alone is a reserved token and cannot name an enum variant;
        // preserve multi-underscore names (`__`, `___`) which are legal
        // identifiers, and map single `_` to `_Field`.
        if raw.len() > 1 {
            pascal = raw;
        } else {
            pascal.push_str("_Field");
        }
    } else if pascal.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        pascal.insert(0, '_');
    }
    if pascal == "Self" {
        pascal.push('_');
    }
    syn::Ident::new(&pascal, ident.span())
}

/// The first clash among a struct's own stable string IDs, or between an
/// own ID and a `#[nested]` field's `prefix.` namespace.
fn string_key_conflict(keys: &[String], nested: &[String]) -> Option<String> {
    let mut seen = HashSet::new();
    for key in keys {
        if !seen.insert(key.as_str()) {
            return Some(format!(
                "duplicate parameter string ID `{key}`: give one field a distinct \
                 `#[param(key = \"...\")]`"
            ));
        }
        if let Some(prefix) = nested.iter().find(|prefix| {
            key.strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
        }) {
            return Some(format!(
                "parameter string ID `{key}` is inside the `{prefix}.` namespace of the \
                 `#[nested]` field `{prefix}`"
            ));
        }
    }
    None
}

#[cfg(test)]
mod string_key_tests {
    use super::string_key_conflict;

    fn own(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn string_key_conflicts_are_compile_errors() {
        assert_eq!(
            string_key_conflict(&own(&["gain", "mix"]), &own(&["osc1"])),
            None
        );
        assert!(
            string_key_conflict(&own(&["gain", "gain"]), &[])
                .is_some_and(|m| m.contains("duplicate parameter string ID `gain`"))
        );
        assert!(
            string_key_conflict(&own(&["osc1.cutoff"]), &own(&["osc1"]))
                .is_some_and(|m| m.contains("`osc1.` namespace"))
        );
        assert_eq!(
            string_key_conflict(&own(&["osc10.cutoff", "osc1"]), &own(&["osc1"])),
            None,
            "only a `prefix.` match is inside the namespace"
        );
    }
}

#[cfg(test)]
mod snake_to_pascal_tests {
    use super::*;
    use proc_macro2::Span;

    fn convert(s: &str) -> String {
        // Keywords need raw-ident syntax to round-trip through `syn::Ident`.
        // Idents starting with a digit aren't constructible at all (not
        // even as `Ident::new_raw`); a leading-`_` ident like `_3band`
        // *is* valid and exercises the same branch after `split('_')`
        // strips the underscore.
        let id = if matches!(s, "type" | "fn" | "let" | "match") {
            syn::Ident::new_raw(s, Span::call_site())
        } else {
            syn::Ident::new(s, Span::call_site())
        };
        snake_to_pascal(&id).to_string()
    }

    #[test]
    fn self_keyword_is_escaped() {
        assert_eq!(convert("self_"), "Self_");
    }

    #[test]
    fn ordinary_snake_case() {
        assert_eq!(convert("gain"), "Gain");
        assert_eq!(convert("low_pass"), "LowPass");
        assert_eq!(convert("multi_word_field"), "MultiWordField");
    }

    #[test]
    fn raw_keyword_ident() {
        assert_eq!(convert("type"), "Type");
    }

    #[test]
    fn leading_digit_prepends_underscore() {
        // `_3band` is a legal Rust ident; `split('_')` strips the leading
        // underscore and the surviving fragment "3band" starts with a
        // digit, which can't begin an enum variant. Guard prepends `_` so
        // the output `_3band` is a valid variant ident.
        assert_eq!(convert("_3band"), "_3band");
    }

    #[test]
    fn all_underscores_produces_valid_variant_ident() {
        // `___` must not collapse to reserved token `_`.
        assert_eq!(convert("___"), "___");
        assert_eq!(convert("__"), "__");
    }
}

#[cfg(test)]
mod param_hints_derive_tests {
    use super::derive_params_tokens;
    use syn::DeriveInput;

    #[test]
    fn flat_and_nested_derive_emits_valid_param_hints_and_static() {
        let flat: DeriveInput = syn::parse_quote! {
            struct FilterParams {
                #[param(
                    id = 1,
                    name = "Cutoff",
                    range = "log(20, 20000)",
                    default = 1000.0,
                    unit = "Hz",
                    desc = "Filter cutoff",
                    detents = [440.0, 1000.0, 1000.0],
                    snap = "cutoff"
                )]
                cutoff: FloatParam,
                #[param(
                    id = 2,
                    name = "Mix",
                    range = "linear(0, 1)",
                    default = 0.5,
                    snap = "auto"
                )]
                mix: FloatParam,
            }
        };
        let flat_tokens = derive_params_tokens(&flat);
        syn::parse2::<syn::File>(flat_tokens.clone())
            .expect("flat derive output must be valid Rust syntax");
        let flat_str = flat_tokens.to_string();
        assert!(flat_str.contains("fn param_hints"));
        assert!(flat_str.contains("fn param_hints_static"));
        assert!(flat_str.contains("Filter cutoff"));
        assert!(flat_str.contains("ParamSnap :: Cutoff"));
        // Duplicate 1000.0 detent was deduped; `mix` with `snap = "auto"` emitted no arm.
        assert!(flat_str.contains("& [440.0 , 1000.0]"));
        assert!(!flat_str.contains("self . mix . id () => :: moose :: params :: ParamHints"));

        let nested: DeriveInput = syn::parse_quote! {
            struct SynthParams {
                #[param(
                    id = 10,
                    name = "Gain",
                    range = "linear(-24, 24)",
                    default = 0.0,
                    unit = "dB",
                    snap = "db"
                )]
                gain: FloatParam,
                #[nested(base = 100)]
                filter: FilterParams,
            }
        };
        let nested_tokens = derive_params_tokens(&nested);
        syn::parse2::<syn::File>(nested_tokens.clone())
            .expect("nested derive output must be valid Rust syntax");
        let nested_str = nested_tokens.to_string();
        assert!(nested_str.contains("NESTED_HINTS"));
        assert!(nested_str.contains("rebase_nested_param_id"));
        assert!(nested_str.contains("param_hints (& self . filter , id)"));
        assert!(nested_str.contains("param_hints_static (__info . id)"));
    }

    #[test]
    fn invalid_snap_emits_single_compile_error() {
        let bad: DeriveInput = syn::parse_quote! {
            struct BadSnap {
                #[param(id = 1, name = "X", range = "linear(0, 1)", default = 0.0, snap = "bogus")]
                x: FloatParam,
            }
        };
        let rendered = derive_params_tokens(&bad).to_string();
        assert_eq!(
            rendered.matches("compile_error !").count(),
            1,
            "invalid snap should emit exactly one spanned compile_error!: {rendered}"
        );
    }

    #[test]
    fn validate_persist_detail_derive_emits_both_methods_and_load_persist() {
        let input: DeriveInput = syn::parse_quote! {
            #[params(validate_persist_detail = "check_blob")]
            struct DetailParams {
                #[param(id = 1, name = "Gain", range = "linear(0, 1)", default = 0.5)]
                gain: FloatParam,
            }
        };
        let tokens = derive_params_tokens(&input);
        syn::parse2::<syn::File>(tokens.clone())
            .expect("validate_persist_detail derive output must be valid Rust syntax");
        let rendered = tokens.to_string();
        assert!(rendered.contains("fn validate_persist_detail"));
        assert!(rendered.contains("fn validate_persist"));
        assert!(rendered.contains("fn load_persist"));
        assert!(rendered.contains("Self :: check_blob (data) . map_err"));
    }

    #[test]
    fn validate_persist_and_detail_together_is_compile_error() {
        let same_attr: DeriveInput = syn::parse_quote! {
            #[params(validate_persist = "check_bool", validate_persist_detail = "check_detail")]
            struct BothInOne {
                #[param(id = 1, name = "X", range = "linear(0, 1)", default = 0.0)]
                x: FloatParam,
            }
        };
        let same_rendered = derive_params_tokens(&same_attr).to_string();
        assert_eq!(
            same_rendered.matches("compile_error !").count(),
            1,
            "same-attr conflict must emit one compile_error!: {same_rendered}"
        );
        assert!(
            same_rendered.contains("validate_persist")
                && same_rendered.contains("validate_persist_detail"),
            "error message should mention both attributes: {same_rendered}"
        );

        let split_attr: DeriveInput = syn::parse_quote! {
            #[params(validate_persist = "check_bool")]
            #[params(validate_persist_detail = "check_detail")]
            struct BothSplit {
                #[param(id = 1, name = "X", range = "linear(0, 1)", default = 0.0)]
                x: FloatParam,
            }
        };
        let split_rendered = derive_params_tokens(&split_attr).to_string();
        assert_eq!(
            split_rendered.matches("compile_error !").count(),
            1,
            "split-attr conflict must emit one compile_error!: {split_rendered}"
        );
        assert!(
            split_rendered.contains("validate_persist")
                && split_rendered.contains("validate_persist_detail"),
            "error message should mention both attributes: {split_rendered}"
        );
    }
}

/// Per-id match arms (`x if x == self.field.id() => body,`).
fn id_arms(bodies: &[(TokenStream2, TokenStream2)]) -> Vec<TokenStream2> {
    bodies
        .iter()
        .map(|(ident, body)| quote! { x if x == self.#ident.id() => #body, })
        .collect()
}

/// D6 dense-index match arms (`N if self.field.id() == id => body,`). The
/// id guard rejects a stale or foreign index, so the caller's fallthrough
/// resolves it by id instead of touching the wrong field.
fn index_arms(bodies: &[(TokenStream2, TokenStream2)]) -> Vec<TokenStream2> {
    bodies
        .iter()
        .enumerate()
        .map(|(idx, (ident, body))| quote! { #idx if self.#ident.id() == id => #body, })
        .collect()
}
