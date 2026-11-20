//! Typed-organelle support for the factory (OQ-1 fix, 2026-11-20).
//!
//! The scheduler could only build `organelle_core::Composed` crates:
//! the dependency list was hard-coded in two places
//! (`setup_test_crate`, `write_assembly_manifest`), the assembler knew
//! only `build() -> Composed`, and nothing checked that a unit claiming
//! to be typed actually was — the OQ-1 probe went fully green on a
//! plain `Organelle` stub with zero typed references.
//!
//! This module holds the shared typed machinery:
//! - [`DepSpec`]: one work-order-declared dependency (path or version),
//!   parsed from the `DEPS:` section, rendered into generated
//!   `Cargo.toml` files, validated (path deps stay inside the
//!   workspace and must point at a crate).
//! - [`check_typedness`]: the typed-import assertion — a unit claiming
//!   typed MUST reference `organelle_typed` and implement
//!   `TypedOrganelle`. Comment-aware: a `// organelle_typed` comment
//!   does not count.
//! - [`extract_codon`]: the `pub const CODON` a typed unit declares,
//!   so the generated assembly test can assert the registered codon
//!   set matches the declared set.
//! - [`find_manifest_files`]: `manifests/*.v1.json` discovery for the
//!   manifest carry-through (worktree → assembly).

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The 8 dependencies every generated crate gets by default. A
/// work-order `DEPS:` entry may not override one of these — the
/// defaults are fixed, and an override would silently change the
/// dependency set every existing work order was built against.
pub const DEFAULT_DEP_NAMES: [&str; 8] = [
    "organelle-core",
    "organelle-contracts",
    "serde",
    "serde_json",
    "thiserror",
    "sha2",
    "hex",
    "rusqlite",
];

pub fn is_default_dep(name: &str) -> bool {
    DEFAULT_DEP_NAMES.contains(&name)
}

/// One work-order-declared dependency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepSpec {
    pub name: String,
    pub source: DepSource,
}

/// Where a declared dependency comes from: a workspace path crate, or
/// a crates.io version (optionally with features).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepSource {
    Path(String),
    Version {
        version: String,
        #[serde(default)]
        features: Vec<String>,
    },
}

fn valid_crate_name(s: &str) -> bool {
    let mut chars = s.chars();
    // Cargo rule: a crate name must start with an ASCII letter
    // (a digit start like `9bad` is not a valid package name).
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_version(s: &str) -> bool {
    // `X.Y` or `X.Y.Z`, digits only. No prerelease/build metadata —
    // the factory pins simple versions; anything fancier is a parse
    // error, not a silent reinterpretation.
    let parts: Vec<&str> = s.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn valid_feature(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Parse one `DEPS:` line.
///
/// Grammar:
/// ```text
/// name = path:/absolute/path
/// name = version:1.2.3
/// name = version:1.2.3;features:derive,foo
/// ```
/// Errors name the offending line; the caller prefixes the section.
pub fn parse_dep_line(line: &str) -> Result<DepSpec, String> {
    let (name, spec) = line.split_once('=').ok_or_else(|| {
        format!("DEPS: missing '=' in `{line}` (want `name = path:/abs` or `name = version:1.2`)")
    })?;
    let name = name.trim();
    if !valid_crate_name(name) {
        return Err(format!("DEPS: `{name}` is not a valid crate name"));
    }
    if is_default_dep(name) {
        return Err(format!(
            "DEPS: `{name}` is a default dependency and cannot be redeclared"
        ));
    }
    let spec = spec.trim();
    let mut source: Option<DepSource> = None;
    let mut features: Vec<String> = Vec::new();
    for part in spec.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, val) = part.split_once(':').ok_or_else(|| {
            format!("DEPS: missing ':' in `{part}` (want `path:...`, `version:...`, or `features:...`)")
        })?;
        match key.trim().to_lowercase().as_str() {
            "path" => {
                if source.is_some() {
                    return Err(format!("DEPS: duplicate source in `{line}`"));
                }
                let p = val.trim();
                if !p.starts_with('/') {
                    return Err(format!(
                        "DEPS: path dep `{name}` must be absolute, got `{p}`"
                    ));
                }
                source = Some(DepSource::Path(p.to_string()));
            }
            "version" => {
                if source.is_some() {
                    return Err(format!("DEPS: duplicate source in `{line}`"));
                }
                let v = val.trim();
                if !valid_version(v) {
                    return Err(format!(
                        "DEPS: bad version `{v}` for `{name}` (want X.Y or X.Y.Z)"
                    ));
                }
                source = Some(DepSource::Version {
                    version: v.to_string(),
                    features: Vec::new(),
                });
            }
            "features" => {
                if !matches!(source, Some(DepSource::Version { .. })) {
                    return Err(format!(
                        "DEPS: `features:` only applies to version deps (in `{line}`)"
                    ));
                }
                for f in val.split(',') {
                    let f = f.trim();
                    if !valid_feature(f) {
                        return Err(format!("DEPS: bad feature `{f}` for `{name}`"));
                    }
                    features.push(f.to_string());
                }
            }
            other => {
                return Err(format!(
                    "DEPS: unknown key `{other}` (want path/version/features)"
                ))
            }
        }
    }
    let mut source = source.ok_or_else(|| format!("DEPS: no source in `{line}`"))?;
    if let DepSource::Version { features: fs, .. } = &mut source {
        *fs = features;
    }
    Ok(DepSpec {
        name: name.to_string(),
        source,
    })
}

/// The workspace root path deps must stay under: `$HOME/workspace`,
/// falling back to the hard-coded home path when `HOME` is unset.
/// Mirrors the scheduler's existing absolute-path convention
/// (`setup_test_crate` hard-codes the same tree).
pub fn workspace_root() -> PathBuf {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => PathBuf::from(h).join("workspace"),
        _ => PathBuf::from("/home/hatch/workspace"),
    }
}

/// Render one dep as a `Cargo.toml` `[dependencies]` line.
///
/// Path deps are validated here (render time, not parse time — the
/// parser is pure): the path must be absolute, must stay under the
/// workspace root, and must contain a `Cargo.toml` (it must be a
/// crate, not an arbitrary directory).
pub fn render_dep(dep: &DepSpec) -> Result<String, String> {
    match &dep.source {
        DepSource::Path(p) => {
            let path = Path::new(p);
            if !path.is_absolute() {
                return Err(format!("dep `{}`: path must be absolute", dep.name));
            }
            let root = workspace_root();
            if !path.starts_with(&root) {
                return Err(format!(
                    "dep `{}`: path `{p}` escapes the workspace ({})",
                    dep.name,
                    root.display()
                ));
            }
            if !path.join("Cargo.toml").is_file() {
                return Err(format!(
                    "dep `{}`: no Cargo.toml at `{p}` (not a crate)",
                    dep.name
                ));
            }
            Ok(format!("{} = {{ path = \"{}\" }}", dep.name, p))
        }
        DepSource::Version { version, features } => {
            if features.is_empty() {
                Ok(format!("{} = \"{}\"", dep.name, version))
            } else {
                let fs: Vec<String> = features.iter().map(|f| format!("\"{f}\"")).collect();
                Ok(format!(
                    "{} = {{ version = \"{}\", features = [{}] }}",
                    dep.name,
                    version,
                    fs.join(", ")
                ))
            }
        }
    }
}

/// Render all declared deps, one line each, in declaration order.
pub fn render_deps(deps: &[DepSpec]) -> Result<String, String> {
    let mut out = String::new();
    for d in deps {
        out.push_str(&render_dep(d)?);
        out.push('\n');
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Typedness check
// ---------------------------------------------------------------------------

/// Strip Rust comments from source, string-aware: `//` inside a string
/// literal is not a comment, and a `"` inside a comment is not a
/// string. Block comments nest (`/* /* */ */`); line comments end at
/// the newline (kept, so line numbers survive).
///
/// The typedness check runs on the stripped source so a comment
/// mentioning `organelle_typed` can never satisfy it.
pub fn strip_rust_comments(source: &str) -> String {
    #[derive(PartialEq, Eq, Clone, Copy)]
    enum State {
        Code,
        LineComment,
        BlockComment(usize),
        Str,
        Char,
        RawStr(usize), // number of `#` in the r#"..."# opener
    }
    let bytes = source.as_bytes();
    // Work in bytes: every copied byte is verbatim, so the output is
    // valid UTF-8 exactly when the input is (comment boundaries are
    // ASCII and can never split a multi-byte char). Converting once
    // at the end avoids mangling non-ASCII text (`b as char`).
    let mut out: Vec<u8> = Vec::with_capacity(source.len());
    let mut i = 0usize;
    let mut state = State::Code;
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        match state {
            State::Code => {
                if b == b'/' && next == Some(b'/') {
                    state = State::LineComment;
                    i += 2;
                } else if b == b'/' && next == Some(b'*') {
                    state = State::BlockComment(1);
                    i += 2;
                } else if b == b'"' {
                    state = State::Str;
                    out.push(b'"');
                    i += 1;
                } else if b == b'\'' {
                    // A char literal `'x'` / `'\n'` / `'\''`; a
                    // lifetime `'a` is NOT a char. Heuristic: a quote
                    // followed by exactly one char (or an escape) and
                    // a closing quote is a char literal; otherwise it
                    // is a lifetime and stays code. Getting this wrong
                    // only affects comment detection inside a char
                    // literal's payload — vanishingly rare in
                    // generated code, and the failure direction is a
                    // missed comment, never a missed typed reference.
                    let is_char = {
                        let rest = &source[i + 1..];
                        let mut cs = rest.chars();
                        match cs.next() {
                            Some('\\') => {
                                let _ = cs.next();
                                cs.next() == Some('\'')
                            }
                            Some(c) if c != '\'' => cs.next() == Some('\''),
                            _ => false,
                        }
                    };
                    if is_char {
                        state = State::Char;
                    }
                    out.push(b'\'');
                    i += 1;
                } else if b == b'r' && (next == Some(b'"') || next == Some(b'#')) {
                    // Raw string r"..." or r#"..."#. Count the hashes.
                    let mut j = i + 1;
                    let mut hashes = 0usize;
                    while j < bytes.len() && bytes[j] == b'#' {
                        hashes += 1;
                        j += 1;
                    }
                    if j < bytes.len() && bytes[j] == b'"' {
                        state = State::RawStr(hashes);
                        out.extend_from_slice(source[i..=j].as_bytes());
                        i = j + 1;
                    } else {
                        out.push(b'r');
                        i += 1;
                    }
                } else {
                    out.push(b);
                    i += 1;
                }
            }
            State::LineComment => {
                if b == b'\n' {
                    state = State::Code;
                    out.push(b'\n');
                }
                i += 1;
            }
            State::BlockComment(depth) => {
                if b == b'/' && next == Some(b'*') {
                    state = State::BlockComment(depth + 1);
                    i += 2;
                } else if b == b'*' && next == Some(b'/') {
                    if depth <= 1 {
                        state = State::Code;
                    } else {
                        state = State::BlockComment(depth - 1);
                    }
                    i += 2;
                } else {
                    if b == b'\n' {
                        out.push(b'\n');
                    }
                    i += 1;
                }
            }
            State::Str => {
                out.push(b);
                if b == b'\\' {
                    // Escape: copy the escaped char verbatim.
                    if let Some(n) = next {
                        out.push(n);
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else if b == b'"' {
                    state = State::Code;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::Char => {
                out.push(b);
                if b == b'\\' {
                    if let Some(n) = next {
                        out.push(n);
                        i += 2;
                    } else {
                        i += 1;
                    }
                } else if b == b'\'' {
                    state = State::Code;
                    i += 1;
                } else {
                    i += 1;
                }
            }
            State::RawStr(hashes) => {
                out.push(b);
                if b == b'"' {
                    // Closer: `"` followed by exactly `hashes` `#`s.
                    let mut ok = true;
                    for k in 0..hashes {
                        if bytes.get(i + 1 + k) != Some(&b'#') {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        for k in 0..hashes {
                            out.push(bytes[i + 1 + k]);
                        }
                        i += 1 + hashes;
                        state = State::Code;
                    } else {
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
        }
    }
    // Only ASCII comment bytes were dropped, so the output is valid
    // UTF-8 exactly when the input is (the input is &str).
    String::from_utf8(out).expect("strip_rust_comments: output must be valid UTF-8")
}

/// The typed-import assertion (OQ-1 fix, part 3).
///
/// A unit claiming typed MUST, in its (comment-stripped) source:
/// 1. reference the `organelle_typed` crate (`use organelle_typed...`
///    or `organelle_typed::...`), and
/// 2. implement the trait (`impl [organelle_typed::]TypedOrganelle for X`).
///
/// The trait impl transitively guarantees `manifest_v1()` exists (the
/// trait requires it — a unit without it does not compile). Returns
/// `Ok(())` when typed, else a message naming exactly what is missing
/// (the message is the typedness error the gates report).
pub fn check_typedness(source: &str) -> Result<(), String> {
    let stripped = strip_rust_comments(source);
    let has_crate_ref = stripped.contains("use organelle_typed")
        || stripped.contains("organelle_typed::");
    if !has_crate_ref {
        return Err(
            "typedness check failed: no organelle_typed reference found \
             (expected `use organelle_typed::{...}` or `organelle_typed::...`)"
                .to_string(),
        );
    }
    let has_impl = stripped.lines().any(|line| {
        let t = line.trim();
        let Some(after_impl) = t.strip_prefix("impl ") else {
            return false;
        };
        // `impl TypedOrganelle for X` or
        // `impl organelle_typed::TypedOrganelle for X` (generics on the
        // impl are not expected in generated units; a generic impl
        // line still contains the trait name before `for`).
        let Some(after_trait) = after_impl
            .find("TypedOrganelle")
            .map(|idx| &after_impl[idx + "TypedOrganelle".len()..])
        else {
            return false;
        };
        after_trait.trim_start().starts_with("for ")
            || after_trait.trim_start().starts_with("for<")
    });
    if !has_impl {
        return Err(
            "typedness check failed: no `impl TypedOrganelle for ...` found \
             (a typed unit must implement organelle_typed::TypedOrganelle)"
                .to_string(),
        );
    }
    Ok(())
}

/// Extract the declared codon from a typed unit's source:
/// `pub const CODON: &str = "pb";`. Returns `None` when the unit
/// declares no such const (the assembly test then falls back to
/// count-only assertions — codons are asserted when declared, never
/// invented).
pub fn extract_codon(source: &str) -> Option<String> {
    let stripped = strip_rust_comments(source);
    for line in stripped.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("pub const CODON") else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let Some((_ty, val)) = rest.split_once('=') else {
            continue;
        };
        let val = val.trim().trim_end_matches(';').trim();
        let Some(inner) = val
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
        else {
            continue;
        };
        if !inner.is_empty() {
            return Some(inner.to_string());
        }
    }
    None
}

/// Typed manifest files in a unit worktree: `manifests/*.v1.json`,
/// sorted by file name. Empty when the unit produced none (the
/// manifest then lives in code via `manifest_v1()` only).
pub fn find_manifest_files(worktree: &Path) -> Vec<PathBuf> {
    let dir = worktree.join("manifests");
    let mut out: Vec<PathBuf> = Vec::new();
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".v1.json") {
            let p = entry.path();
            if p.is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_path_dep() {
        let d = parse_dep_line(
            "organelle-typed = path:/home/hatch/workspace/organelles/crates/organelle-typed",
        )
        .unwrap();
        assert_eq!(d.name, "organelle-typed");
        assert_eq!(
            d.source,
            DepSource::Path(
                "/home/hatch/workspace/organelles/crates/organelle-typed".to_string()
            )
        );
    }

    #[test]
    fn parses_version_dep_with_features() {
        let d = parse_dep_line("foo = version:1.2.3;features:derive,alloc").unwrap();
        assert_eq!(
            d.source,
            DepSource::Version {
                version: "1.2.3".to_string(),
                features: vec!["derive".to_string(), "alloc".to_string()],
            }
        );
    }

    #[test]
    fn rejects_default_override_and_bad_forms() {
        assert!(parse_dep_line("serde = version:1.0").is_err());
        assert!(parse_dep_line("organelle-core = path:/x").is_err());
        assert!(parse_dep_line("no-equals-here").is_err());
        assert!(parse_dep_line("foo = path:relative/path").is_err());
        assert!(parse_dep_line("foo = version:abc").is_err());
        assert!(parse_dep_line("foo = version:1").is_err());
        assert!(parse_dep_line("foo = features:derive").is_err());
        assert!(parse_dep_line("foo = path:/a;version:1.0").is_err());
        assert!(parse_dep_line("9bad = version:1.0").is_err());
    }

    #[test]
    fn renders_deps() {
        assert_eq!(
            render_dep(&DepSpec {
                name: "foo".into(),
                source: DepSource::Version {
                    version: "1.2".into(),
                    features: vec![],
                },
            })
            .unwrap(),
            "foo = \"1.2\""
        );
        assert_eq!(
            render_dep(&DepSpec {
                name: "foo".into(),
                source: DepSource::Version {
                    version: "1.2".into(),
                    features: vec!["derive".into()],
                },
            })
            .unwrap(),
            "foo = { version = \"1.2\", features = [\"derive\"] }"
        );
        // Path outside the workspace is refused.
        assert!(render_dep(&DepSpec {
            name: "evil".into(),
            source: DepSource::Path("/etc/passwd".into()),
        })
        .is_err());
        // Path inside the workspace but not a crate is refused.
        assert!(render_dep(&DepSpec {
            name: "nope".into(),
            source: DepSource::Path("/home/hatch/workspace/does-not-exist-xyz".into()),
        })
        .is_err());
        // The real organelle-typed crate renders.
        assert!(render_dep(&DepSpec {
            name: "organelle-typed".into(),
            source: DepSource::Path(
                "/home/hatch/workspace/organelles/crates/organelle-typed".into()
            ),
        })
        .is_ok());
    }

    const TYPED_SRC: &str = r#"
use organelle_typed::{TypedOrganelle, TypedOutcome, TypedError};
pub struct ProbeAdapter;
impl TypedOrganelle for ProbeAdapter {
    type Input = ProbeInput;
    type Output = ProbeOutput;
    fn manifest_v1(&self) -> OrganelleManifestV1 { manifest_v1() }
    fn handle_typed(&self, _c: &EnvironmentCapsule, _h: &dyn HostRef, _op: &str, _i: ProbeInput) -> Result<TypedOutcome<ProbeOutput>, TypedError> { todo!() }
}
"#;

    const STUB_SRC: &str = r#"
use organelle_core::{Organelle, OrganelleError};
pub struct ProbeAdapter;
impl Organelle for ProbeAdapter {
    fn name(&self) -> &str { "probe" }
    fn layer(&self) -> Layer { Layer::Global }
    fn mutation_class(&self) -> MutationClass { MutationClass::ReadOnly }
    fn inputs(&self) -> Vec<TypeRef> { vec![] }
    fn outputs(&self) -> Vec<TypeRef> { vec![] }
    fn execute(&self, _i: &[TypedValue]) -> Result<Vec<TypedValue>, OrganelleError> { Ok(vec![]) }
}
"#;

    #[test]
    fn typedness_accepts_typed_and_rejects_stub() {
        assert!(check_typedness(TYPED_SRC).is_ok());
        let err = check_typedness(STUB_SRC).unwrap_err();
        assert!(err.contains("typedness check failed"), "{err}");
        assert!(err.contains("organelle_typed"), "{err}");
    }

    #[test]
    fn typedness_rejects_comment_only_references() {
        // A stub that MENTIONS the typed types in comments only.
        let sneaky = format!(
            "{STUB_SRC}\n// use organelle_typed::{{TypedOrganelle}} — see, typed!\n/* impl TypedOrganelle for ProbeAdapter {{}} */\n"
        );
        assert!(check_typedness(&sneaky).is_err());
        // A string literal mentioning the crate does not count either
        // (it is not a `use` or a path reference).
        let stringy = format!(
            "{STUB_SRC}\nfn f() -> &'static str {{ \"organelle_typed::TypedOrganelle\" }}\n"
        );
        assert!(check_typedness(&stringy).is_err());
    }

    #[test]
    fn typedness_requires_the_impl_not_just_the_import() {
        let import_only = "use organelle_typed::TypedOrganelle;\npub struct X;\n";
        let err = check_typedness(import_only).unwrap_err();
        assert!(err.contains("no `impl TypedOrganelle for"), "{err}");
    }

    #[test]
    fn typedness_accepts_qualified_impl() {
        let src = "use organelle_typed::TypedOrganelle;\nimpl organelle_typed::TypedOrganelle for X {\n}\n";
        assert!(check_typedness(src).is_ok());
    }

    #[test]
    fn strips_comments_but_keeps_strings() {
        let src = "let a = 1; // organelle_typed here\nlet u = \"http://x\"; /* block\norganelle_typed\n*/ let b = 2;";
        let stripped = strip_rust_comments(src);
        assert!(!stripped.contains("organelle_typed"));
        assert!(stripped.contains("\"http://x\""));
        assert!(stripped.contains("let a = 1;"));
        assert!(stripped.contains("let b = 2;"));
    }

    #[test]
    fn extracts_codon() {
        let src = "pub const CODON: &str = \"pb\";\npub const VERSION: &str = \"0.1.0\";\n";
        assert_eq!(extract_codon(src).as_deref(), Some("pb"));
        assert_eq!(extract_codon("pub struct X;"), None);
        // A commented-out CODON does not count.
        assert_eq!(extract_codon("// pub const CODON: &str = \"zz\";"), None);
    }

    #[test]
    fn finds_manifest_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(find_manifest_files(dir.path()).is_empty());
        std::fs::create_dir_all(dir.path().join("manifests")).unwrap();
        std::fs::write(dir.path().join("manifests/a.v1.json"), "{}").unwrap();
        std::fs::write(dir.path().join("manifests/b.v1.json"), "{}").unwrap();
        std::fs::write(dir.path().join("manifests/not-a-manifest.json"), "{}").unwrap();
        let found = find_manifest_files(dir.path());
        assert_eq!(found.len(), 2);
        assert!(found[0].ends_with("a.v1.json"));
        assert!(found[1].ends_with("b.v1.json"));
    }
}
