//! A relative source URL is resolved against the map, which may live in
//! a different directory from both the input and the output JavaScript.
use crate::directory::CliError;
use serde_json::value::{RawValue, to_raw_value};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write;
use std::path::Path;

/// Encode filesystem names exactly once. A literal '#' or '?' in a file name
/// must not create a fragment or query in the sourceMappingURL comment.
pub fn encode_component(name: &OsStr) -> String {
    let mut out = String::with_capacity(name.len());
    for &byte in name.as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            write!(out, "%{byte:02X}").unwrap();
        }
    }
    out
}

fn is_relative_url(url: &str) -> bool {
    if url.starts_with(['/', '\\']) {
        return false;
    }
    // Includes file:, webpack:, data:, https: and Windows drive prefixes.
    !url.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-.".contains(&c))
    })
}

fn map_dir(path: &Path) -> Result<std::path::PathBuf, CliError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    parent.canonicalize().map_err(|source| CliError::ReadDir {
        path: parent.to_path_buf(),
        source,
    })
}

/// Return the URL prefix pointing from the output directory to the input
/// map directory. Only filesystem components are encoded here. Existing
/// source URLs may already contain percent escapes, queries or fragments.
fn directory_prefix(input: &Path, output: &Path) -> Result<String, CliError> {
    if input.parent() == output.parent() {
        return Ok(String::new());
    }
    let from = map_dir(output)?;
    let to = map_dir(input)?;
    let mut prefix = String::new();
    for ancestor in from.ancestors() {
        if let Ok(rest) = to.strip_prefix(ancestor) {
            for name in rest.iter() {
                prefix.push_str(&encode_component(name));
                prefix.push('/');
            }
            return Ok(prefix);
        }
        prefix.push_str("../");
    }
    // Windows can have distinct volume roots. A relative link between
    // them is impossible, so use the absolute path with URL separators.
    let path = to.to_string_lossy().replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    Ok(format!("{path}/"))
}

/// Keep the large mappings and sourcesContent fields borrowed. Relocation
/// only changes the output name and the base of relative source references.
pub fn relocate_map(json: &str, input_map: &Path, output_js: &Path) -> Result<Vec<u8>, CliError> {
    let mut fields: BTreeMap<String, &RawValue> = serde_json::from_str(json)?;
    let name = output_js.file_name().unwrap_or_default().to_string_lossy();
    let file = to_raw_value(&name)?;
    let updated;
    fields.insert("file".into(), &file);

    let prefix = directory_prefix(input_map, output_js)?;
    if !prefix.is_empty() {
        let root: Option<String> = fields
            .get("sourceRoot")
            .map(|raw| serde_json::from_str(raw.get()))
            .transpose()?
            .flatten();
        let root = root.as_deref().unwrap_or_default();
        if is_relative_url(root) {
            let mut sources: Vec<Option<String>> = fields
                .get("sources")
                .map(|raw| serde_json::from_str(raw.get()))
                .transpose()?
                .unwrap_or_default();
            if !root.is_empty() || sources.iter().flatten().all(|s| is_relative_url(s)) {
                updated = to_raw_value(&format!("{prefix}{root}"))?;
                fields.insert("sourceRoot".into(), &updated);
            } else {
                // A new sourceRoot could also prefix absolute URLs in a mixed
                // map. Rebase the relative entries individually instead.
                for source in sources.iter_mut().flatten().filter(|s| is_relative_url(s)) {
                    source.insert_str(0, &prefix);
                }
                updated = to_raw_value(&sources)?;
                fields.insert("sources".into(), &updated);
            }
        }
    }
    Ok(serde_json::to_vec(&fields)?)
}
