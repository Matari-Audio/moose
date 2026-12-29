//! Pack a staged factory tree without converting or renaming its presets.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use moose_utils::preset::parse_preset_file;
use moose_utils::state::{StateParse, parse_state};
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

use crate::Res;

const USAGE: &str = "cargo moose pack-presets <factory.presets> <output.zip>";

pub(crate) fn pack(args: &[String]) -> Res {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let [input, output] = args else {
        return Err(USAGE.into());
    };
    let root = Path::new(input).components().as_path();
    let Some(name) = root.file_name().and_then(|s| s.to_str()) else {
        return Err(USAGE.into());
    };
    if !name.ends_with(".presets") || name == ".presets" || !root.symlink_metadata()?.is_dir() {
        return Err(format!("expected a real <stem>.presets directory: {input}").into());
    }
    let mut files = BTreeMap::new();
    collect(root, name, &mut files)?;
    if files.is_empty() {
        return Err(format!("no presets in {input}").into());
    }

    // Buffer only the compressed bank so invalid inputs never create an output.
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .last_modified_time(DateTime::default());
    let mut product = None;
    let mut ids = HashSet::new();
    for (entry, path) in &files {
        let bytes = fs::read(path).map_err(|e| format!("{entry}: {e}"))?;
        let (meta, state) =
            parse_preset_file(&bytes).ok_or_else(|| format!("{entry}: invalid TRPS preset"))?;
        // The runtime reader tolerates bytes after the declared state.
        let meta_len =
            u32::from_le_bytes(bytes[8..12].try_into().expect("parsed TRPS header")) as usize;
        if bytes.len() != 20 + meta_len + state.len() {
            return Err(format!("{entry}: trailing data after preset").into());
        }
        if meta.name.trim().is_empty()
            || meta.uuid.trim().is_empty()
            || meta.name.contains('\0')
            || meta.uuid.contains('\0')
            || !ids.insert(meta.uuid)
        {
            return Err(format!("{entry}: invalid name or invalid/duplicate preset ID").into());
        }
        let expected = product.unwrap_or_default();
        match parse_state(&state, expected) {
            StateParse::Ok(_) => product = Some(expected),
            StateParse::WrongPlugin { found, .. } if product.is_none() => product = Some(found),
            StateParse::WrongPlugin { .. } => return Err(format!("{entry}: mixed products").into()),
            _ => return Err(format!("{entry}: invalid preset state").into()),
        }
        zip.start_file(entry.as_str(), options)
            .map_err(|e| format!("{entry}: {e}"))?;
        zip.write_all(&bytes)?;
    }
    let archive = zip.finish().map_err(|e| e.to_string())?.into_inner();
    let mut file = File::create_new(output).map_err(|e| format!("{output}: {e}"))?;
    if let Err(e) = file.write_all(&archive) {
        drop(file);
        if let Err(cleanup) = fs::remove_file(output) {
            return Err(format!("{output}: {e} (cleanup failed: {cleanup})").into());
        }
        return Err(format!("{output}: {e}").into());
    }
    println!(
        "Packed {} presets into {output} ({} bytes)",
        files.len(),
        archive.len()
    );
    Ok(())
}

fn collect(path: &Path, entry: &str, files: &mut BTreeMap<String, PathBuf>) -> Res {
    let name = entry.rsplit('/').next().unwrap_or_default();
    if !portable(name) {
        return Err(format!("non-portable preset path: {entry:?}").into());
    }
    let kind = path.symlink_metadata()?.file_type();
    if kind.is_dir() {
        if entry.matches('/').count() > moose_core::presets::MAX_WALK_DEPTH {
            return Err(format!("{entry}: exceeds preset discovery depth").into());
        }
        let mut seen = HashSet::new();
        for child in fs::read_dir(path)? {
            let child = child?;
            let name = child
                .file_name()
                .into_string()
                .map_err(|_| format!("{entry}: non-UTF-8 filename"))?;
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(format!("case-insensitive path collision: {entry}/{name}").into());
            }
            collect(&child.path(), &format!("{entry}/{name}"), files)?;
        }
    } else if kind.is_file() {
        files.insert(entry.to_owned(), path.to_owned());
    } else {
        return Err(format!("{entry}: symlink or special file").into());
    }
    Ok(())
}

// Restrict components to portable ASCII so case and Unicode normalization
// cannot merge distinct entries on extraction.
fn portable(name: &str) -> bool {
    let upper = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && name.len() <= 255
        && !name.ends_with([' ', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii() && !b.is_ascii_control() && !br#"<>:"/\|?*"#.contains(&b))
        && !matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !matches!(
            upper.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
}
