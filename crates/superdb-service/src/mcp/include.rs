//! The query tool's include files (Go's `include.go`).

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use superdb_compiler::srcfiles::Input;

use super::json::{self, J, Node};
use super::{Server, ToolError, invalid_args};

/// Bounds the number of include files listed in the server's instructions
/// and the include argument's description.
const MAX_LISTED_INCLUDES: usize = 50;

/// Decodes the include argument of the query tool (Go's
/// `includeArg.UnmarshalJSON`): an array of file names or, for clients
/// whose forms make arrays awkward (e.g., n8n), a string of file names
/// separated by commas.  `raw` is a valid JSON value.
pub(super) fn parse_include_arg(raw: &[u8]) -> Result<Vec<String>, String> {
    const MSG: &str = "include must be an array of strings or a string";
    let node = json::parse(raw).map_err(|_| MSG.to_string())?;
    match &node {
        // null unmarshals into a string without error.
        Node::Null(_) => Ok(Vec::new()),
        Node::String(_) => {
            let s = json::unquote(raw);
            Ok(s.split(',')
                .map(|name| String::from_utf8_lossy(json::trim_space(name.as_bytes())).into_owned())
                .filter(|name| !name.is_empty())
                .collect())
        }
        Node::Array(elems, _) => elems
            .iter()
            .map(|e| match e {
                // null leaves an element empty.
                Node::Null(_) => Ok(String::new()),
                Node::String(_) => {
                    let (a, b) = e.span();
                    Ok(json::unquote(&raw[a..b]))
                }
                _ => Err(MSG.to_string()),
            })
            .collect(),
        _ => Err(MSG.to_string()),
    }
}

impl Server {
    /// Go's `includeSchema`.
    pub(super) fn include_schema(&self) -> J {
        let mut desc = r#"SuperSQL source files on the server whose text precedes the query in the
order given, e.g., ["common.spq"], so the query may use the constants, functions,
and operators they declare.  The names are relative to the server's include
directory.  A string of names separated by commas is also accepted."#
            .to_string();
        let mut items = vec![("type".to_string(), J::str("string"))];
        let files = self.include_files();
        if !files.is_empty() {
            desc.push_str(&format!("  The include files are {}.", files.join(", ")));
            // Listing the files as the items' enum lets a client offer
            // them as choices (e.g., n8n prefills the argument with the
            // first).  The list is a snapshot, so a client sees a file
            // added later when it lists the tools again.
            items.push(("enum".into(), J::strs(&files)));
        }
        J::Obj(vec![
            ("type".into(), J::str("array")),
            ("items".into(), J::Obj(items).sorted()),
            ("description".into(), J::Str(desc)),
        ])
        .sorted()
    }

    /// Go's `includeFiles`: the names of the .spq files in the include
    /// directory and its subdirectories, sorted, or none if there are none
    /// or there are more than [`MAX_LISTED_INCLUDES`].  Files with other
    /// names may still be included.
    pub(super) fn include_files(&self) -> Vec<String> {
        let dir = Path::new(&self.opts.include_dir);
        let mut files = Vec::new();
        // Go's filepath.WalkDir, which visits entries in lexical order and
        // doesn't follow symbolic links (not even the root's).
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return files;
        };
        if meta.is_dir() {
            walk(dir, "", &mut files);
        }
        if files.len() > MAX_LISTED_INCLUDES {
            return Vec::new();
        }
        files.sort();
        files
    }

    /// Go's `includeInputs`: the source inputs of the include files named
    /// by `names`.  A file must be in the include directory: a name that
    /// is absolute, contains "..", or resolves (e.g., via a symbolic link)
    /// outside the directory is rejected so a client can't read other
    /// files on the server (e.g., by way of a parse error's message).
    pub(super) fn include_inputs(&self, names: &[String]) -> Result<Vec<Input>, ToolError> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        if self.opts.include_dir.is_empty() {
            return Err(invalid_args(
                "include is not available since the server has no include directory",
            ));
        }
        let mut inputs = Vec::new();
        for name in names {
            let q = superdb_sio::go_quote(name.as_bytes());
            if !is_local(name) {
                return Err(invalid_args(format!(
                    "include {q} must be a relative path within the include directory"
                )));
            }
            match read_in_root(Path::new(&self.opts.include_dir), name) {
                Ok(text) => inputs.push(Input::Plain {
                    name: name.clone(),
                    text,
                }),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    return Err(invalid_args(format!(
                        "include {q}: no such file in the include directory"
                    )));
                }
                // Don't reveal the server's file system beyond name.
                Err(_) => {
                    return Err(invalid_args(format!(
                        "include {q}: file can't be read from the include directory"
                    )));
                }
            }
        }
        Ok(inputs)
    }
}

/// Appends the .spq files under `dir` to `files` as paths relative to the
/// include directory (`rel` is `dir`'s), stopping once there are more than
/// [`MAX_LISTED_INCLUDES`].  It returns false to stop.
fn walk(dir: &Path, rel: &str, files: &mut Vec<String>) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().into_owned();
        let path = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let Ok(ft) = e.file_type() else {
            continue;
        };
        if ft.is_file() && name.ends_with(".spq") {
            files.push(path.clone());
        }
        if files.len() > MAX_LISTED_INCLUDES {
            return false;
        }
        if ft.is_dir() && !walk(&e.path(), &path, files) {
            return false;
        }
    }
    true
}

/// Go's `filepath.IsLocal` (Unix): `path` is not empty, not absolute, and
/// doesn't escape its directory lexically.
fn is_local(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') {
        return false;
    }
    let mut depth = 0i64;
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => depth += 1,
        }
    }
    true
}

/// Go's `readInRoot`: the text of the regular file `name` in `dir`
/// (Go's `os.OpenInRoot`), which fails if `name` resolves, following
/// symbolic links, outside `dir`.
fn read_in_root(dir: &Path, name: &str) -> std::io::Result<String> {
    let root = dir.canonicalize()?;
    let path = resolve_in_root(&root, name)?;
    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let b = std::fs::read(&path)?;
    // Go keeps a file's bytes as they are where they aren't UTF-8; Rust's
    // source text is UTF-8, so such bytes become U+FFFD (see
    // DIVERGENCES.md).
    Ok(String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Resolves `name` in `root`, a canonical directory, following symbolic
/// links one component at a time as Go's `os.Root` does: a link's target
/// is resolved relative to the link's directory, and any step outside
/// `root` fails.
fn resolve_in_root(root: &Path, name: &str) -> std::io::Result<PathBuf> {
    let escapes = || std::io::Error::other("path escapes from parent");
    // The components still to resolve, last first.
    let mut todo: Vec<String> = name.split('/').rev().map(str::to_string).collect();
    // The resolved path below root.
    let mut cur: Vec<String> = Vec::new();
    let mut links = 0;
    while let Some(part) = todo.pop() {
        match part.as_str() {
            "" | "." => continue,
            ".." => {
                if cur.pop().is_none() {
                    return Err(escapes());
                }
                continue;
            }
            _ => {}
        }
        let mut path = root.to_path_buf();
        path.extend(&cur);
        path.push(&part);
        let meta = std::fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            links += 1;
            if links > 255 {
                return Err(std::io::Error::other("too many levels of symbolic links"));
            }
            let target = std::fs::read_link(&path)?;
            if target.is_absolute() {
                // An absolute target is within root only if it names a
                // path under root.
                let rel = target.strip_prefix(root).map_err(|_| escapes())?;
                cur.clear();
                for c in rel.components().rev() {
                    if let Component::Normal(c) = c {
                        todo.push(c.to_string_lossy().into_owned());
                    }
                }
            } else {
                let t = target.to_string_lossy().into_owned();
                todo.extend(t.split('/').rev().map(str::to_string));
            }
            continue;
        }
        cur.push(part);
    }
    let mut path = root.to_path_buf();
    path.extend(&cur);
    Ok(path)
}

/// Go's `CheckIncludeDir`: an error if `dir`, an include directory (see
/// [`super::Options::include_dir`]), is not empty and isn't a directory.
pub fn check_include_dir(dir: &str) -> Result<(), String> {
    if dir.is_empty() {
        return Ok(());
    }
    match std::fs::metadata(dir) {
        Err(e) => Err(format!(
            "include directory: {}",
            superdb_sio::goerr::path_error("stat", dir, &e)
        )),
        Ok(m) if !m.is_dir() => Err(format!("include directory {dir} is not a directory")),
        Ok(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_local, parse_include_arg};

    #[test]
    fn locality() {
        for p in ["a", "a/b", ".", "a/../b", "a/.."] {
            assert!(is_local(p), "{p}");
        }
        for p in ["", "/a", "..", "../a", "a/../..", "a/../../b"] {
            assert!(!is_local(p), "{p}");
        }
    }

    #[test]
    fn include_arg() {
        assert_eq!(
            parse_include_arg(br#"" a.spq, ,b.spq ""#).unwrap(),
            vec!["a.spq", "b.spq"]
        );
        assert_eq!(
            parse_include_arg(br#"["a",null]"#).unwrap(),
            vec!["a".to_string(), String::new()]
        );
        assert!(parse_include_arg(b"[1]").is_err());
        assert!(parse_include_arg(b"null").unwrap().is_empty());
    }
}
