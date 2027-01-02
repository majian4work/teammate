//! Epoch 2 schema guards (`docs/design/EPOCH2.md` §2, §5): layer isolation of the `.proto`
//! sources, the accepted Buf descriptors and the committed generated code; stable-ID-only
//! references in L1/L3; and wire round-trips that preserve unknown fields and enum values.
//!
//! Sources are read with a small Protobuf tokenizer (comments and string literals are
//! handled structurally, never matched line by line), and the same rules are applied to
//! the descriptors Buf produced in `buf-baseline.json`. `cargo xtask protocol check` runs
//! the import rule against a fresh Buf image of the current sources as well.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use buffa::{EnumValue, Message};
use tmate_protocol::epoch2::{l1, l2, l3};

const LAYERS: [&str; 3] = ["l1", "l2", "l3"];

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn proto_root() -> PathBuf {
    crate_dir().join("proto")
}

fn files_with_extension(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_with_extension(&path, ext, out);
        } else if path.extension().is_some_and(|e| e == ext) {
            out.push(path);
        }
    }
}

fn layer_of(file: &str) -> Option<&'static str> {
    LAYERS
        .into_iter()
        .find(|layer| file.starts_with(&format!("teammate/{layer}/")))
}

// ---------------------------------------------------------------------------------------
// Minimal structural `.proto` reader
// ---------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Str(String),
    Num(String),
    Punct(char),
}

fn tokenize(src: &str) -> Vec<Tok> {
    let chars: Vec<char> = src.chars().collect();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '"' || c == '\'' {
            let mut value = String::new();
            i += 1;
            while i < chars.len() && chars[i] != c {
                if chars[i] == '\\' {
                    i += 1;
                }
                if let Some(ch) = chars.get(i) {
                    value.push(*ch);
                }
                i += 1;
            }
            i += 1;
            toks.push(Tok::Str(value));
        } else if c.is_ascii_alphabetic() || c == '_' || c == '.' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '_' | '.'))
            {
                i += 1;
            }
            toks.push(Tok::Ident(chars[start..i].iter().collect()));
        } else if c.is_ascii_digit() || c == '-' {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.') {
                i += 1;
            }
            toks.push(Tok::Num(chars[start..i].iter().collect()));
        } else {
            toks.push(Tok::Punct(c));
            i += 1;
        }
    }
    toks
}

#[derive(Debug, Default, PartialEq)]
struct ProtoFile {
    package: String,
    imports: Vec<String>,
    messages: Vec<MessageDecl>,
}

#[derive(Debug, PartialEq)]
struct MessageDecl {
    name: String,
    fields: Vec<FieldDecl>,
}

#[derive(Debug, PartialEq)]
struct FieldDecl {
    name: String,
    map: bool,
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Tok {
        let tok = self
            .toks
            .get(self.pos)
            .cloned()
            .expect("unexpected end of .proto");
        self.pos += 1;
        tok
    }

    fn is_ident(&self, word: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(w)) if w == word)
    }

    fn is_punct(&self, c: char) -> bool {
        self.peek() == Some(&Tok::Punct(c))
    }

    fn ident(&mut self) -> String {
        match self.next() {
            Tok::Ident(w) => w,
            other => panic!("expected identifier, found {other:?}"),
        }
    }

    fn expect(&mut self, c: char) {
        let tok = self.next();
        assert_eq!(tok, Tok::Punct(c), "expected `{c}`");
    }

    /// Skips one statement: up to `;`, or a `{ .. }` block if one opens first.
    fn skip_statement(&mut self) {
        let mut depth = 0usize;
        loop {
            match self.next() {
                Tok::Punct('{') => depth += 1,
                Tok::Punct('}') => {
                    depth -= 1;
                    if depth == 0 {
                        return;
                    }
                }
                Tok::Punct(';') if depth == 0 => return,
                _ => {}
            }
        }
    }

    fn file(mut self) -> ProtoFile {
        let mut file = ProtoFile::default();
        while self.peek().is_some() {
            if self.is_ident("import") {
                self.next();
                if self.is_ident("public") || self.is_ident("weak") {
                    self.next();
                }
                match self.next() {
                    Tok::Str(path) => file.imports.push(path),
                    other => panic!("import without a path: {other:?}"),
                }
                self.expect(';');
            } else if self.is_ident("package") {
                self.next();
                file.package = self.ident();
                self.expect(';');
            } else if self.is_ident("message") {
                self.next();
                let name = self.ident();
                self.message(name, &mut file.messages);
            } else {
                self.skip_statement();
            }
        }
        file
    }

    fn message(&mut self, name: String, out: &mut Vec<MessageDecl>) {
        self.expect('{');
        let mut fields = Vec::new();
        while !self.is_punct('}') {
            if self.is_ident("message") {
                self.next();
                let nested = format!("{name}.{}", self.ident());
                self.message(nested, out);
            } else if self.is_ident("oneof") {
                self.next();
                self.ident();
                self.expect('{');
                while !self.is_punct('}') {
                    if self.is_ident("option") || self.is_punct(';') {
                        self.skip_statement();
                    } else {
                        fields.push(self.field());
                    }
                }
                self.expect('}');
            } else if ["enum", "extend", "reserved", "option", "extensions"]
                .iter()
                .any(|w| self.is_ident(w))
                || self.is_punct(';')
            {
                self.skip_statement();
            } else {
                fields.push(self.field());
            }
        }
        self.expect('}');
        out.push(MessageDecl { name, fields });
    }

    fn field(&mut self) -> FieldDecl {
        if ["optional", "repeated", "required"]
            .iter()
            .any(|w| self.is_ident(w))
        {
            self.next();
        }
        let map = self.is_ident("map");
        if map {
            self.next();
            while !self.is_punct('>') {
                self.next();
            }
            self.next();
        } else {
            self.ident();
        }
        let name = self.ident();
        self.skip_statement();
        FieldDecl { name, map }
    }
}

fn parse_proto(src: &str) -> ProtoFile {
    Parser {
        toks: tokenize(src),
        pos: 0,
    }
    .file()
}

/// Every `.proto` under `proto/`, keyed by its `/`-separated path relative to `proto/`.
fn source_files() -> BTreeMap<String, ProtoFile> {
    let root = proto_root();
    let mut paths = Vec::new();
    files_with_extension(&root, "proto", &mut paths);
    paths
        .into_iter()
        .map(|path| {
            let rel = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, parse_proto(&fs::read_to_string(&path).unwrap()))
        })
        .collect()
}

/// The accepted schemas as Buf parsed them (`buf-baseline.json`).
fn baseline_files() -> Vec<serde_json::Value> {
    let image: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(crate_dir().join("buf-baseline.json")).unwrap())
            .unwrap();
    image["file"]
        .as_array()
        .expect("buf image file list")
        .clone()
}

// ---------------------------------------------------------------------------------------
// Layer isolation
// ---------------------------------------------------------------------------------------

fn transitive_imports(graph: &BTreeMap<String, Vec<String>>, file: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut stack = graph.get(file).cloned().unwrap_or_default();
    while let Some(next) = stack.pop() {
        if seen.insert(next.clone()) {
            stack.extend(graph.get(&next).cloned().unwrap_or_default());
        }
    }
    seen
}

/// No layer reaches another, directly or transitively (§5 isolation gate; L2 in
/// particular never sees L1 or L3).
fn layer_violations(graph: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    let mut violations = Vec::new();
    for file in graph.keys() {
        let Some(layer) = layer_of(file) else {
            continue;
        };
        for import in transitive_imports(graph, file) {
            if layer_of(&import).is_some_and(|target| target != layer) {
                violations.push(format!("{file} reaches {import}"));
            }
        }
    }
    violations
}

#[test]
fn proto_sources_never_import_across_layers() {
    let files = source_files();
    for layer in LAYERS {
        let package = format!("teammate.{layer}.v1");
        assert!(
            files
                .iter()
                .any(|(path, f)| layer_of(path) == Some(layer) && f.package == package),
            "missing schema for {package}"
        );
    }
    let graph = files
        .iter()
        .map(|(path, f)| (path.clone(), f.imports.clone()))
        .collect();
    let violations = layer_violations(&graph);
    assert!(violations.is_empty(), "{violations:#?}");
}

#[test]
fn accepted_descriptors_never_import_across_layers() {
    let graph: BTreeMap<String, Vec<String>> = baseline_files()
        .iter()
        .map(|file| {
            let deps = file["dependency"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|d| d.as_str().unwrap().to_string())
                .collect();
            (file["name"].as_str().unwrap().to_string(), deps)
        })
        .collect();
    assert!(
        LAYERS
            .iter()
            .all(|l| graph.keys().any(|f| layer_of(f) == Some(l)))
    );
    let violations = layer_violations(&graph);
    assert!(violations.is_empty(), "{violations:#?}");
}

#[test]
fn proto_reader_is_structural_not_line_based() {
    let parsed = parse_proto(
        r#"syntax = "proto3";
package teammate.l2.v1; // trailing comment
/* import "teammate/l1/v1/hidden.proto"; */
import "common/a.proto"; // import "teammate/l3/v1/also_hidden.proto";
import public
  "teammate/l1/v1/split.proto" ;
message Outer {
  option deprecated = true;
  string pane_id = 1 [json_name = "p"]; // string server_id = 9;
  message Inner { map<string, uint64> by_pane = 1; }
  oneof body { string a_id = 2; uint64 b = 3; }
  reserved 4, 5; reserved "old";
  enum E { E_UNSPECIFIED = 0; }
}
"#,
    );
    assert_eq!(parsed.package, "teammate.l2.v1");
    assert_eq!(
        parsed.imports,
        ["common/a.proto", "teammate/l1/v1/split.proto"]
    );
    let fields: Vec<(&str, &str, bool)> = parsed
        .messages
        .iter()
        .flat_map(|m| {
            m.fields
                .iter()
                .map(|f| (m.name.as_str(), f.name.as_str(), f.map))
        })
        .collect();
    assert_eq!(
        fields,
        [
            ("Outer.Inner", "by_pane", true),
            ("Outer", "pane_id", false),
            ("Outer", "a_id", false),
            ("Outer", "b", false),
        ]
    );

    let graph = BTreeMap::from([
        (
            "teammate/l2/v1/a.proto".to_string(),
            parse_proto(r#"import "common/x.proto";"#).imports,
        ),
        (
            "common/x.proto".to_string(),
            parse_proto("import 'teammate/l1/v1/envelope.proto';").imports,
        ),
    ]);
    assert_eq!(
        layer_violations(&graph),
        ["teammate/l2/v1/a.proto reaches teammate/l1/v1/envelope.proto"]
    );
}

/// Rust tokens relevant to paths: identifiers (raw identifiers unprefixed), `::` and single
/// punctuation. Comments and string/char literals are skipped, so whitespace, line breaks
/// or comments inside a path never hide a segment.
fn rust_tokens(src: &str) -> Vec<String> {
    let chars: Vec<char> = src.chars().collect();
    // Unicode identifiers (`λ`) must start and continue a word alike, or the scan stalls.
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut tokens = Vec::new();
    let mut i = 0;
    let skip_string = |mut i: usize, hashes: usize| -> usize {
        // `i` is just past the opening quote.
        while i < chars.len() {
            if hashes == 0 && chars[i] == '\\' {
                i += 2;
                continue;
            }
            if chars[i] == '"'
                && chars[i + 1..]
                    .iter()
                    .take(hashes)
                    .filter(|c| **c == '#')
                    .count()
                    == hashes
            {
                return i + 1 + hashes;
            }
            i += 1;
        }
        i
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '"' {
            i = skip_string(i + 1, 0);
        } else if c == '\'' {
            // Char literal (`'x'`, `'\n'`) or lifetime (`'a`).
            if next == Some('\\') {
                i += 2;
                while i < chars.len() && chars[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if chars.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
                while i < chars.len() && is_ident(chars[i]) {
                    i += 1;
                }
            }
        } else if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < chars.len() && is_ident(chars[i]) {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let hashes = chars[i..].iter().take_while(|c| **c == '#').count();
            if matches!(word.as_str(), "r" | "br" | "b" | "c" | "cr")
                && chars.get(i + hashes) == Some(&'"')
                && (hashes == 0 || word.ends_with('r'))
            {
                i = skip_string(i + hashes + 1, hashes);
            } else if word == "r" && hashes == 1 && chars.get(i + 1).is_some_and(|c| is_ident(*c)) {
                let start = i + 1;
                i = start;
                while i < chars.len() && is_ident(chars[i]) {
                    i += 1;
                }
                tokens.push(chars[start..i].iter().collect());
            } else {
                tokens.push(word);
            }
        } else if c == ':' && next == Some(':') {
            tokens.push("::".into());
            i += 2;
        } else {
            tokens.push(c.to_string());
            i += 1;
        }
    }
    tokens
}

/// Path references a generated file could use to reach another layer: absolute
/// (`crate::`, `::teammate::lN`), through the wrapper (`epoch2`), relative (`lN::`,
/// `super::lN`, `super :: lN`) or imported (`use super::{lN as peer};`).
fn cross_layer_references(source: &str, own: &str) -> Vec<String> {
    let mut found = Vec::new();
    for other in LAYERS.into_iter().filter(|l| *l != own) {
        if source.contains(&format!("teammate.{other}.")) {
            found.push(format!("teammate.{other}."));
        }
    }
    let tokens = rust_tokens(source);
    let mut in_use = false;
    for (at, token) in tokens.iter().enumerate() {
        let prev = at.checked_sub(1).map(|i| tokens[i].as_str());
        let next = tokens.get(at + 1).map(String::as_str);
        match token.as_str() {
            "use" => in_use = true,
            ";" => in_use = false,
            // `pub(crate)` is visibility; every other `crate` is a path root.
            "crate" if prev == Some("(") && next == Some(")") => {}
            "crate" | "epoch2" => found.push(format!("`{token}` path")),
            "include" if next == Some("!") => found.push("include!".into()),
            layer
                if LAYERS.contains(&layer)
                    && layer != own
                    && (in_use || prev == Some("::") || next == Some("::")) =>
            {
                found.push(format!("{layer} path segment"));
            }
            _ => {}
        }
    }
    found
}

#[test]
fn generated_files_never_reference_other_layers() {
    let generated = crate_dir().join("src/generated");
    let mut files = Vec::new();
    files_with_extension(&generated, "rs", &mut files);
    let mut all = Vec::new();
    for entry in fs::read_dir(&generated).unwrap() {
        all.push(entry.unwrap().path());
    }
    assert_eq!(
        all.len(),
        files.len(),
        "src/generated holds only generated .rs files"
    );
    let mut layers_seen = BTreeSet::new();
    for path in files {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let layer = LAYERS
            .into_iter()
            .find(|l| name.starts_with(&format!("teammate.{l}.")))
            .unwrap_or_else(|| panic!("src/generated/{name} belongs to no known layer"));
        layers_seen.insert(layer);
        let found = cross_layer_references(&fs::read_to_string(&path).unwrap(), layer);
        assert!(found.is_empty(), "src/generated/{name}: {found:?}");
    }
    assert_eq!(layers_seen.len(), LAYERS.len());
}

#[test]
fn generated_scan_catches_relative_references() {
    for leaked in [
        "pub x: super::l1::Envelope,",
        "use l3::Kind;",
        "type T = super::super::l1::Kind;",
        "let k = ::teammate::l3::Kind::KIND_UNSPECIFIED;",
        "// from teammate.l1.v1",
        "use crate::epoch2::l1;",
        "use super::{l1 as peer};",
        "use super::{self, l3};",
        "pub x: super :: l1 :: Envelope,",
        "type T = super::\n    l1\n    ::Kind;",
        "type T = super:: /* hop */ l1::Kind;",
        "let k = r#l3::Kind::A;",
        "type X = <super::l1 as Trait>::Y;",
        "include ! (\"x.rs\");",
    ] {
        assert!(!cross_layer_references(leaked, "l2").is_empty(), "{leaked}");
    }
    for clean in [
        "pub kind: ::buffa::EnumValue<super::super::Kind>,",
        "let l1_len = 3; // l1 cache",
        "fn el1::x() {}",
        "use super::*;",
        "let s = \"super::l1::Envelope\"; // l1::X",
        "/* use super::l1; */ let x = 1;",
        "let s = r#\"use l1::X;\"#;",
        "fn f<'a>(x: &'a L1) -> char { 'l' }",
        "let l1 = 2; let y = l1 + 1;",
        "use super::Kind; let l1 = 0;",
    ] {
        assert!(cross_layer_references(clean, "l2").is_empty(), "{clean}");
    }
}

/// Scans `source` on a worker thread so a scanner that stops advancing fails the test
/// instead of hanging CI.
fn scan_with_deadline(source: &'static str) -> Vec<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(cross_layer_references(source, "l2")));
    rx.recv_timeout(std::time::Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("scanner stalled on {source:?}"))
}

#[test]
fn rust_scan_advances_over_unicode_identifiers() {
    for clean in [
        "let λ = 1;",
        "fn größe(ñ: u8) -> u8 { ñ }",
        "let café_l1 = 2; let 变量 = café_l1;",
        "let s = 'λ'; let t = \"λ::l1\";",
    ] {
        assert!(scan_with_deadline(clean).is_empty(), "{clean}");
    }
    for leaked in [
        "let λ = 1; use super::l1;",
        "fn größe() -> super::l3::Kind { todo!() }",
        "let x = λ::l1::Envelope::default();",
    ] {
        assert!(!scan_with_deadline(leaked).is_empty(), "{leaked}");
    }
    assert_eq!(rust_tokens("λ::l1"), ["λ", "::", "l1"]);
}

#[test]
fn json_planes_never_use_generated_types() {
    let src = crate_dir().join("src");
    for file in ["l0.rs", "l2.rs"] {
        let source = fs::read_to_string(src.join(file)).unwrap();
        for needle in ["epoch2", "buffa", "generated/"] {
            assert!(!source.contains(needle), "src/{file} references `{needle}`");
        }
    }
}

/// Business-layer paths (`l1::`, `super::{l1 as x}`, `crate::..`) plus any use of the
/// listed identifiers, judged on Rust tokens so spacing, line breaks, comments and strings
/// neither hide nor fake a reference.
fn epoch2_plane_references(source: &str, forbidden: &[&str]) -> Vec<String> {
    let mut found = cross_layer_references(source, "l0");
    for token in rust_tokens(source) {
        if forbidden.contains(&token.as_str()) {
            found.push(format!("`{token}`"));
        }
    }
    found
}

/// The Epoch 2 Hello is L0: JSON only, readable without generated code (EPOCH2.md §2).
/// The frame codec is layer-agnostic and may only use the Protobuf runtime generically.
const HELLO_FORBIDDEN: &[&str] = &["buffa", "generated", "prost"];
const FRAME_FORBIDDEN: &[&str] = &["generated", "prost"];

#[test]
fn epoch2_hello_and_frame_never_reference_business_layers() {
    let dir = crate_dir().join("src").join("epoch2");
    for (file, forbidden) in [
        ("hello.rs", HELLO_FORBIDDEN),
        ("cross_epoch.rs", HELLO_FORBIDDEN),
        ("frame.rs", FRAME_FORBIDDEN),
    ] {
        let source = fs::read_to_string(dir.join(file)).unwrap();
        let found = epoch2_plane_references(&source, forbidden);
        assert!(found.is_empty(), "src/epoch2/{file}: {found:?}");
    }
}

#[test]
fn epoch2_plane_scan_catches_path_bypasses() {
    for leaked in [
        "use super::{l1 as peer};",
        "use super::super::{self, l3};",
        "type E = super :: super :: l2 :: Envelope;",
        "use crate::epoch2::l1::Envelope;",
        "let x: ::buffa::bytes::Bytes;",
        "use buffa as b;",
        "use super::super::generated;",
        "let k = r#l3::Kind::A;",
        "use crate as root;",
        "pub(in crate::l1) fn f() {}",
    ] {
        assert!(
            !epoch2_plane_references(leaked, HELLO_FORBIDDEN).is_empty(),
            "{leaked}"
        );
    }
    for clean in [
        "use super::frame::{Layer, read_full};",
        "// the Hello never uses buffa or l1::Envelope",
        "let s = \"crate::l1::generated\";",
        "let l1_limits = 3; let buffa_free = true;",
        "pub(crate) fn read_full() {}",
    ] {
        assert!(
            epoch2_plane_references(clean, HELLO_FORBIDDEN).is_empty(),
            "{clean}"
        );
    }
    assert!(epoch2_plane_references("fn f<M: buffa::Message>() {}", FRAME_FORBIDDEN).is_empty());
}

// ---------------------------------------------------------------------------------------
// Stable-ID rule (AGENTS.md §2)
// ---------------------------------------------------------------------------------------

/// Entities with stable IDs that an L1/L3 `*_id` field may reference.
const STABLE_ENTITIES: &[&str] = &[
    "node",
    "workspace",
    "pane",
    "team",
    "message",
    "request",
    "correlation",
    "instance",
    "stream",
    "dispatch",
    "todo",
    "approval",
    "report",
];

/// Mutable, display-only labels: allowed as presentation next to the stable ID they
/// describe, never as the reference itself.
const DISPLAY_WORDS: &[&str] = &["name", "title", "label", "alias", "slug"];

/// Ephemeral addresses (`server/wN/tN/pN`) are resolved client-side right before use and
/// never travel as a field in L1/L3.
const EPHEMERAL_WORDS: &[&str] = &["address", "index"];

fn last_word(name: &str) -> &str {
    name.rsplit('_').next().unwrap()
}

fn is_stable_reference(field: &str) -> bool {
    let base = field
        .strip_suffix("_ids")
        .or_else(|| field.strip_suffix("_id"));
    match base {
        None => false,
        Some(base) => STABLE_ENTITIES.contains(&last_word(base)),
    }
}

/// Display subjects whose stable ID carries another entity's name: a server is a Mesh node.
const SUBJECT_ID_ALIASES: &[(&str, &str)] = &[("server", "node")];

/// Whether the stable reference `field` identifies exactly `subject`: `{subject}_id(s)`, or
/// an explicit alias (`server_node_id` for `server_alias`). `workspace_owner_node_id` and
/// `workspace_pane_id` identify another entity, not the workspace.
fn labels_entity(field: &str, subject: &str) -> bool {
    let Some(base) = field
        .strip_suffix("_ids")
        .or_else(|| field.strip_suffix("_id"))
    else {
        return false;
    };
    base == subject
        || SUBJECT_ID_ALIASES
            .iter()
            .any(|(s, entity)| *s == subject && base == format!("{s}_{entity}"))
}

/// Stable-ID violations in one message. `fields` are `(name, is_map)`.
fn stable_id_violations(message: &str, fields: &[(String, bool)]) -> Vec<String> {
    let mut out = Vec::new();
    let names: Vec<&str> = fields.iter().map(|(n, _)| n.as_str()).collect();
    let header = message == "Envelope" || message.ends_with(".Envelope");
    for (name, map) in fields {
        let word = last_word(name);
        if *map
            && DISPLAY_WORDS
                .iter()
                .any(|d| name.contains(&format!("by_{d}")))
        {
            out.push(format!("{message}.{name}: keyed by a display label"));
            continue;
        }
        let is_reference = name == "id"
            || name.ends_with("_id")
            || name.ends_with("_ids")
            || ["key", "keys", "ref", "refs"].contains(&word);
        if is_reference {
            if name != "id" && !is_stable_reference(name) {
                out.push(format!("{message}.{name}: not a stable-ID reference"));
            }
            continue;
        }
        if EPHEMERAL_WORDS.contains(&word) {
            out.push(format!("{message}.{name}: ephemeral address"));
            continue;
        }
        if !DISPLAY_WORDS.contains(&word) {
            continue;
        }
        if header {
            out.push(format!("{message}.{name}: display label in a frame header"));
            continue;
        }
        // `workspace_name` must sit next to `workspace_id`; a bare `name` next to `id` or
        // any stable `*_id` of the record it labels.
        let subject = name
            .strip_suffix(&format!("_{word}"))
            .map(|s| s.trim_start_matches("display_"))
            .filter(|s| !s.is_empty() && *s != "display");
        let keyed = match subject {
            Some(subject) => names.iter().any(|n| labels_entity(n, subject)),
            None => names.iter().any(|n| *n == "id" || is_stable_reference(n)),
        };
        if !keyed {
            out.push(format!(
                "{message}.{name}: display label without the stable ID it describes"
            ));
        }
    }
    out
}

#[test]
fn l1_and_l3_sources_reference_by_stable_ids() {
    let mut checked = 0;
    for (path, file) in source_files() {
        if !matches!(layer_of(&path), Some("l1" | "l3")) {
            continue;
        }
        for message in &file.messages {
            let fields: Vec<(String, bool)> = message
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.map))
                .collect();
            checked += fields.len();
            let violations = stable_id_violations(&message.name, &fields);
            assert!(violations.is_empty(), "{path}: {violations:#?}");
        }
    }
    assert!(checked > 0);
}

/// Stable-ID violations in the messages of one descriptor file. Map fields are judged by
/// their own name; the synthesized `*Entry` messages (`key` / `value`) are not user fields.
fn descriptor_violations(file: &serde_json::Value) -> (usize, Vec<String>) {
    fn walk(prefix: &str, message: &serde_json::Value, out: &mut Vec<String>) {
        let name = format!("{prefix}{}", message["name"].as_str().unwrap());
        fn is_map_entry(n: &serde_json::Value) -> bool {
            n["options"]["mapEntry"].as_bool() == Some(true)
        }
        let nested: Vec<&serde_json::Value> = message["nestedType"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        let map_entries: BTreeSet<String> = nested
            .iter()
            .filter(|n| is_map_entry(n))
            .map(|n| format!("{name}.{}", n["name"].as_str().unwrap()))
            .collect();
        let fields: Vec<(String, bool)> = message["field"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|f| {
                let type_name = f["typeName"].as_str().unwrap_or_default();
                let map = map_entries
                    .iter()
                    .any(|m| type_name.trim_start_matches('.').ends_with(m.as_str()));
                (f["name"].as_str().unwrap().to_string(), map)
            })
            .collect();
        out.extend(stable_id_violations(&name, &fields));
        for child in nested.iter().filter(|n| !is_map_entry(n)) {
            walk(&format!("{name}."), child, out);
        }
    }
    let mut violations = Vec::new();
    let messages = file["messageType"].as_array().into_iter().flatten();
    let mut count = 0;
    for message in messages {
        count += 1;
        walk("", message, &mut violations);
    }
    (count, violations)
}

#[test]
fn l1_and_l3_descriptors_reference_by_stable_ids() {
    let mut violations = Vec::new();
    let mut messages = 0;
    for file in baseline_files() {
        let name = file["name"].as_str().unwrap();
        if !matches!(layer_of(name), Some("l1" | "l3")) {
            continue;
        }
        let (count, found) = descriptor_violations(&file);
        messages += count;
        violations.extend(found);
    }
    assert!(messages > 0);
    assert!(violations.is_empty(), "{violations:#?}");
}

#[test]
fn descriptor_scan_skips_synthesized_map_entries() {
    // `map<string, Member> members_by_pane_id = 2;` as Buf describes it.
    let file = serde_json::json!({
        "name": "teammate/l3/v1/team.proto",
        "messageType": [{
            "name": "Team",
            "field": [
                {"name": "team_id"},
                {"name": "members_by_pane_id", "typeName": ".teammate.l3.v1.Team.MembersByPaneIdEntry"},
            ],
            "nestedType": [
                {"name": "MembersByPaneIdEntry", "options": {"mapEntry": true},
                 "field": [{"name": "key"}, {"name": "value"}]},
                {"name": "Member", "field": [{"name": "pane_id"}, {"name": "member_key"}]},
            ],
        }],
    });
    let (count, violations) = descriptor_violations(&file);
    assert_eq!(count, 1);
    // Only the real nested message is walked; the map entry's `key` is not a field.
    assert_eq!(
        violations,
        ["Team.Member.member_key: not a stable-ID reference"]
    );

    let by_name = serde_json::json!({
        "messageType": [{
            "name": "Team",
            "field": [
                {"name": "team_id"},
                {"name": "panes_by_name", "typeName": ".teammate.l3.v1.Team.PanesByNameEntry"},
            ],
            "nestedType": [{"name": "PanesByNameEntry", "options": {"mapEntry": true},
                            "field": [{"name": "key"}, {"name": "value"}]}],
        }],
    });
    assert_eq!(
        descriptor_violations(&by_name).1,
        ["Team.panes_by_name: keyed by a display label"]
    );
}

#[test]
fn stable_id_rule_separates_display_labels_from_references() {
    let check = |message: &str, fields: &[(&str, bool)]| {
        let fields: Vec<(String, bool)> = fields.iter().map(|(n, m)| (n.to_string(), *m)).collect();
        stable_id_violations(message, &fields)
    };
    // Display labels next to the stable ID they describe are fine.
    assert!(check("Workspace", &[("workspace_id", false), ("name", false)]).is_empty());
    assert!(check("Team", &[("id", false), ("display_name", false)]).is_empty());
    assert!(
        check(
            "Pane",
            &[
                ("pane_id", false),
                ("workspace_id", false),
                ("workspace_name", false)
            ]
        )
        .is_empty()
    );
    assert!(
        check("Server", &[("node_id", false), ("server_alias", false)]).len() == 1,
        "`server_alias` must sit next to a `server*_id` stable reference"
    );
    assert!(
        check(
            "Server",
            &[("server_node_id", false), ("server_alias", false)]
        )
        .is_empty()
    );
    assert!(check("Members", &[("members_by_pane_id", true)]).is_empty());
    assert!(
        check(
            "Pane",
            &[("workspace_ids", false), ("workspace_name", false)]
        )
        .is_empty()
    );
    assert!(check("Event", &[("origin_node_id", false), ("pane_ids", false)]).is_empty());

    // References by mutable or ephemeral labels are rejected.
    for (message, fields) in [
        ("Dispatch", vec![("workspace_name", false)]),
        (
            "Dispatch",
            vec![("pane_id", false), ("workspace_name", false)],
        ),
        ("Ref", vec![("name", false)]),
        ("Route", vec![("server_id", false)]),
        ("Route", vec![("workspace_key", false)]),
        ("Route", vec![("workspace_name_id", false)]),
        ("Target", vec![("pane_id", false), ("pane_index", false)]),
        ("Target", vec![("address", false)]),
        ("Index", vec![("team_id", false), ("panes_by_name", true)]),
        (
            "Index",
            vec![("team_id", false), ("members_by_alias_v2", true)],
        ),
        ("Envelope", vec![("pane_id", false), ("pane_name", false)]),
        (
            "Pane",
            vec![
                ("workspace_owner_node_id", false),
                ("workspace_name", false),
            ],
        ),
        (
            "Pane",
            vec![("workspace_peer_id", false), ("workspace_name", false)],
        ),
        ("Pane", vec![("pane_id", false), ("pane_ws_name", false)]),
        (
            "Pane",
            vec![("workspace_pane_id", false), ("workspace_name", false)],
        ),
        (
            "Pane",
            vec![("workspace_team_ids", false), ("workspace_name", false)],
        ),
        ("Pane", vec![("pane_node_id", false), ("pane_name", false)]),
    ] {
        assert!(!check(message, &fields).is_empty(), "{message} {fields:?}");
    }
}

/// Field 1000, wire type 0 (varint), value 42: unknown to every current schema.
const UNKNOWN_FIELD: [u8; 3] = [0xC0, 0x3E, 0x2A];

fn with_unknown_field(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.extend_from_slice(&UNKNOWN_FIELD);
    bytes
}

#[test]
fn l1_envelope_round_trips_and_preserves_unknowns() {
    let envelope = l1::Envelope {
        request_id: 7,
        kind: l1::Kind::KIND_EVENT.into(),
        revision: Some(0),
        instance_id: Some("inst-1".into()),
        ..Default::default()
    };
    let bytes = envelope.encode_to_vec();
    assert_eq!(l1::Envelope::decode_from_slice(&bytes).unwrap(), envelope);
    assert_eq!(
        l1::Envelope::decode_from_slice(&l1::Envelope::default().encode_to_vec())
            .unwrap()
            .revision,
        None,
        "absent revision must stay distinguishable from revision 0"
    );

    let wire = with_unknown_field(bytes);
    let decoded = l1::Envelope::decode_from_slice(&wire).unwrap();
    assert!(!decoded.__buffa_unknown_fields.is_empty());
    assert_eq!(decoded.encode_to_vec(), wire);
}

/// Enum values added by a newer peer survive decode and re-encode on every layer, in
/// both the frame header (`Kind`, `Operation`) and the error body (`ErrorCode`).
#[test]
fn every_layer_preserves_unknown_enum_values() {
    const NEW_KIND: i32 = 77;
    const NEW_OPERATION: i32 = 4242;
    const NEW_CODE: i32 = 900;

    let l1_env = l1::Envelope {
        kind: EnumValue::from(NEW_KIND),
        operation: EnumValue::from(NEW_OPERATION),
        ..Default::default()
    };
    let l1_wire = with_unknown_field(l1_env.encode_to_vec());
    let l1_back = l1::Envelope::decode_from_slice(&l1_wire).unwrap();
    assert_eq!(l1_back.kind, EnumValue::Unknown(NEW_KIND));
    assert_eq!(l1_back.operation, EnumValue::Unknown(NEW_OPERATION));
    assert_eq!(l1_back.encode_to_vec(), l1_wire);
    let l1_err = l1::Error {
        code: EnumValue::from(NEW_CODE),
        ..Default::default()
    };
    let l1_err_back = l1::Error::decode_from_slice(&l1_err.encode_to_vec()).unwrap();
    assert_eq!(l1_err_back.code, EnumValue::Unknown(NEW_CODE));

    let l2_env = l2::Envelope {
        kind: EnumValue::from(NEW_KIND),
        operation: EnumValue::from(NEW_OPERATION),
        pane_id: "pane-1".into(),
        ..Default::default()
    };
    let l2_wire = with_unknown_field(l2_env.encode_to_vec());
    let l2_back = l2::Envelope::decode_from_slice(&l2_wire).unwrap();
    assert_eq!(l2_back.kind, EnumValue::Unknown(NEW_KIND));
    assert_eq!(l2_back.operation, EnumValue::Unknown(NEW_OPERATION));
    assert_eq!(l2_back.encode_to_vec(), l2_wire);
    let l2_err = l2::Error {
        code: EnumValue::from(NEW_CODE),
        ..Default::default()
    };
    let l2_err_back = l2::Error::decode_from_slice(&l2_err.encode_to_vec()).unwrap();
    assert_eq!(l2_err_back.code, EnumValue::Unknown(NEW_CODE));

    let l3_env = l3::Envelope {
        message_id: "msg-1".into(),
        kind: EnumValue::from(NEW_KIND),
        operation: EnumValue::from(NEW_OPERATION),
        ..Default::default()
    };
    let l3_wire = with_unknown_field(l3_env.encode_to_vec());
    let l3_back = l3::Envelope::decode_from_slice(&l3_wire).unwrap();
    assert_eq!(l3_back.kind, EnumValue::Unknown(NEW_KIND));
    assert_eq!(l3_back.operation, EnumValue::Unknown(NEW_OPERATION));
    assert_eq!(l3_back.encode_to_vec(), l3_wire);
    let l3_err = l3::Error {
        code: EnumValue::from(NEW_CODE),
        ..Default::default()
    };
    let l3_err_back = l3::Error::decode_from_slice(&l3_err.encode_to_vec()).unwrap();
    assert_eq!(l3_err_back.code, EnumValue::Unknown(NEW_CODE));
}

#[test]
fn l2_envelope_round_trips_stream_offsets() {
    let envelope = l2::Envelope {
        request_id: 3,
        kind: l2::Kind::KIND_STREAM.into(),
        pane_id: "pane-1".into(),
        stream_id: Some(9),
        offset: Some(0),
        end_of_stream: true,
        ..Default::default()
    };
    let decoded = l2::Envelope::decode_from_slice(&envelope.encode_to_vec()).unwrap();
    assert_eq!(decoded, envelope);
    assert_eq!(decoded.offset, Some(0));
}

#[test]
fn l3_envelope_round_trips_routing_and_errors() {
    let envelope = l3::Envelope {
        message_id: "msg-1".into(),
        origin_node_id: "node-a".into(),
        destination_node_id: "node-b".into(),
        kind: l3::Kind::KIND_RESPONSE.into(),
        correlation_id: Some("msg-0".into()),
        ..Default::default()
    };
    assert_eq!(
        l3::Envelope::decode_from_slice(&envelope.encode_to_vec()).unwrap(),
        envelope
    );
    let error = l3::Error {
        code: l3::ErrorCode::ERROR_CODE_UNREACHABLE.into(),
        message: "no route".into(),
        ..Default::default()
    };
    assert_eq!(
        l3::Error::decode_from_slice(&error.encode_to_vec()).unwrap(),
        error
    );
}
