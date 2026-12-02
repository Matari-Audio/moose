//! `#[derive(ParamEnum)]` and `#[derive(ParamIndex)]`.

use proc_macro::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput, Fields, Lit, Variant, punctuated::Punctuated, token::Comma};

/// The unit variants of a fieldless enum, or the compile error to emit.
fn unit_variants<'a>(
    ast: &'a DeriveInput,
    derive: &str,
) -> Result<&'a Punctuated<Variant, Comma>, syn::Error> {
    let Data::Enum(data) = &ast.data else {
        return Err(syn::Error::new_spanned(
            ast,
            format!("{derive} can only be derived on enums"),
        ));
    };
    if data.variants.is_empty() {
        return Err(syn::Error::new_spanned(
            ast,
            format!("{derive} requires at least one variant"),
        ));
    }
    if let Some(v) = data
        .variants
        .iter()
        .find(|v| !matches!(v.fields, Fields::Unit))
    {
        return Err(syn::Error::new_spanned(
            v,
            format!("{derive} variants must be unit variants (no fields)"),
        ));
    }
    Ok(&data.variants)
}

/// The string value of `#[<key> = "..."]` on `v`, if present.
fn str_attr(v: &Variant, key: &str) -> Result<Option<String>, syn::Error> {
    for attr in &v.attrs {
        if !attr.path().is_ident(key) {
            continue;
        }
        let nv = attr.meta.require_name_value()?;
        return match &nv.value {
            syn::Expr::Lit(syn::ExprLit {
                lit: Lit::Str(lit), ..
            }) => Ok(Some(lit.value())),
            other => Err(syn::Error::new_spanned(
                other,
                format!("#[{key} = \"...\"] takes a string literal"),
            )),
        };
    }
    Ok(None)
}

/// Display names (`#[name]`) and stable ids (`#[id]`), each defaulting to
/// the variant identifier. Ids must be non-empty and unique.
fn names_and_ids(
    variants: &Punctuated<Variant, Comma>,
) -> Result<(Vec<String>, Vec<String>), syn::Error> {
    let mut names = Vec::with_capacity(variants.len());
    let mut ids: Vec<String> = Vec::with_capacity(variants.len());
    for v in variants {
        let ident = v.ident.to_string();
        names.push(str_attr(v, "name")?.unwrap_or_else(|| ident.clone()));
        let id = str_attr(v, "id")?.unwrap_or(ident);
        if id.is_empty() {
            return Err(syn::Error::new_spanned(v, "#[id] must not be empty"));
        }
        if ids.contains(&id) {
            return Err(syn::Error::new_spanned(
                v,
                format!("duplicate ParamEnum id \"{id}\""),
            ));
        }
        ids.push(id);
    }
    Ok((names, ids))
}

pub(crate) fn derive_param_enum(input: TokenStream) -> TokenStream {
    let ast: DeriveInput = syn::parse(input).expect("Failed to parse input for ParamEnum derive");
    match param_enum_impl(&ast) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn param_enum_impl(ast: &DeriveInput) -> Result<proc_macro2::TokenStream, syn::Error> {
    let enum_name = &ast.ident;
    let variants = unit_variants(ast, "ParamEnum")?;
    let (names, ids) = names_and_ids(variants)?;
    let count = variants.len();
    let idents: Vec<_> = variants.iter().map(|v| &v.ident).collect();
    let indices: Vec<_> = (0..count).collect();
    let first_variant = idents[0];

    Ok(quote! {
        #[allow(clippy::expl_impl_clone_on_copy)]
        impl Clone for #enum_name {
            fn clone(&self) -> Self { *self }
        }
        impl Copy for #enum_name {}
        impl PartialEq for #enum_name {
            fn eq(&self, other: &Self) -> bool {
                ::moose::params::ParamEnum::to_index(self) == ::moose::params::ParamEnum::to_index(other)
            }
        }
        impl Eq for #enum_name {}

        impl ::moose::params::__private::Sealed for #enum_name {}

        impl ::moose::params::ParamEnum for #enum_name {
            fn from_index(index: usize) -> Self {
                match index {
                    #(#indices => Self::#idents,)*
                    _ => Self::#first_variant,
                }
            }

            fn to_index(&self) -> usize {
                match self {
                    #(Self::#idents => #indices,)*
                }
            }

            fn name(&self) -> &'static str {
                match self {
                    #(Self::#idents => #names,)*
                }
            }

            fn variant_count() -> usize {
                #count
            }

            fn variant_names() -> &'static [&'static str] {
                &[#(#names),*]
            }

            fn stable_id(&self) -> &'static str {
                match self {
                    #(Self::#idents => #ids,)*
                }
            }

            fn variant_ids() -> &'static [&'static str] {
                &[#(#ids),*]
            }
        }
    })
}

pub(crate) fn derive_param_index(input: TokenStream) -> TokenStream {
    let ast: DeriveInput = syn::parse(input).expect("Failed to parse input for ParamIndex derive");
    let variants = match unit_variants(&ast, "ParamIndex") {
        Ok(v) => v,
        Err(err) => return err.to_compile_error().into(),
    };
    let idents: Vec<_> = variants.iter().map(|v| &v.ident).collect();
    param_index_impl(&ast.ident, &idents).into()
}

/// `impl ParamIndex` for `enum_name`, dense in the order of `idents`.
pub(crate) fn param_index_impl(
    enum_name: &syn::Ident,
    idents: &[&syn::Ident],
) -> proc_macro2::TokenStream {
    let count = idents.len();
    let indices: Vec<_> = (0..count).collect();
    quote! {
        impl ::moose::params::ParamIndex for #enum_name {
            const COUNT: usize = #count;
            fn index(self) -> usize {
                match self {
                    #(Self::#idents => #indices,)*
                }
            }
        }
    }
}
