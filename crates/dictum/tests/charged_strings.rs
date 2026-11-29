//! A string a rule computes is built with `engine::frame::Text`, which charges
//! `max_alloc` before each write. Building a `String` first and charging it after
//! (the removed `built` helper, `Value::string`) let `string([s, s, ...])` allocate
//! gigabytes under a one-megabyte limit, and the same mistake had been fixed one
//! builtin at a time before (sort, then `toJSON`, `join`, `upper` and the slices).
//! This test reads the crate's source and fails on any `Str::Shared` built outside
//! the files that own it.
//!
//! `Text::copy` charges before it copies, but not for a string built just to be
//! copied: `t.Format(layout)` formatted into a `String` first, 95 MB for a 100 MB
//! layout under a one-megabyte limit. So the test also fails on `Text::copy(f, &x, ..)`.
//! A value's text is already a `&str`; the `&` borrows a local `String`.

use std::path::{Path, PathBuf};

use quote::ToTokens;
use syn::visit::Visit;

/// The files that may build `Str::Shared` directly, and why.
const OWNERS: &[(&str, &str)] = &[
    ("engine/value.rs", "defines Str and shares strings that already exist"),
    ("engine/frame.rs", "Text, the charged builder"),
    ("func.rs", "a host function's String: the host allocated it, so there is nothing to charge first"),
];

/// The calls that may copy a local `String`: the file, the local and why its size is
/// bounded. The list must match exactly.
const BOUNDED_COPIES: &[(&str, &str, &str)] =
    &[("engine/interp.rs", "decoded", "base64_decode stops at what is left of max_alloc")];

#[test]
fn no_string_is_built_aside_and_then_copied() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect(&src, &mut files);
    let mut found = Vec::new();
    for file in &files {
        let shown = file.strip_prefix(&src).unwrap_or(file).display().to_string();
        let text = std::fs::read_to_string(file).unwrap();
        for (line, local) in copied_locals(&text).unwrap_or_else(|e| panic!("cannot parse {shown}: {e}")) {
            found.push((shown.clone(), local, line));
        }
    }
    let unlisted: Vec<_> = found
        .iter()
        .filter(|(file, local, _)| !BOUNDED_COPIES.iter().any(|(f, l, _)| f == file && l == local))
        .map(|(file, local, line)| format!("crates/dictum/src/{file}:{line} `{local}`"))
        .collect();
    assert!(
        unlisted.is_empty(),
        "These calls build a string and then copy it with Text::copy:\n  {}\n\n\
         The first string is not charged to max_alloc. Write into a `Text` instead \
         (crates/dictum/src/engine/frame.rs): `write_with` for a writer whose length is not known \
         first, `reserve` then `write_reserved` for one whose length is. If the length is bounded, \
         add the call to BOUNDED_COPIES in crates/dictum/tests/charged_strings.rs with the reason.",
        unlisted.join("\n  ")
    );
    for (file, local, _) in BOUNDED_COPIES {
        assert!(
            found.iter().any(|(f, l, _)| f == file && l == local),
            "BOUNDED_COPIES lists {file} `{local}`, which is no longer copied; remove it"
        );
    }
}

#[test]
fn the_check_reports_a_copied_local() {
    let text = r#"
        fn format(f: &mut Frame<'_>) -> Res<'static> { let out = String::new(); Text::copy(f, &out, span) }
        fn part(f: &mut Frame<'_>, s: &str) -> Res<'static> { Text::copy(f, s.get(1..).unwrap_or(""), span) }
    "#;
    assert_eq!(copied_locals(text), Ok(vec![(2, "out".to_owned())]));
}

/// The line and the borrowed expression of each `Text::copy(f, &x, ..)`.
fn copied_locals(text: &str) -> Result<Vec<(usize, String)>, String> {
    struct Copies(Vec<(usize, String)>);
    impl<'ast> Visit<'ast> for Copies {
        fn visit_expr_call(&mut self, c: &'ast syn::ExprCall) {
            use syn::spanned::Spanned;
            let callee = c.func.to_token_stream().to_string().replace(' ', "");
            if let (true, Some(syn::Expr::Reference(r))) = (callee.ends_with("Text::copy"), c.args.iter().nth(1)) {
                self.0.push((c.span().start().line, r.expr.to_token_stream().to_string()));
            }
            syn::visit::visit_expr_call(self, c);
        }
    }
    let file = syn::parse_file(text).map_err(|e| e.to_string())?;
    let mut copies = Copies(Vec::new());
    copies.visit_file(&file);
    Ok(copies.0)
}

#[test]
fn computed_strings_are_built_with_text() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect(&src, &mut files);
    assert!(
        files.iter().any(|f| f.ends_with("engine/frame.rs")),
        "found no src/engine/frame.rs under {}; update this test to the new layout",
        src.display()
    );
    let mut found = Vec::new();
    for file in &files {
        let shown = file.strip_prefix(&src).unwrap_or(file).display().to_string();
        if OWNERS.iter().any(|(owner, _)| shown == *owner) {
            continue;
        }
        match std::fs::read_to_string(file).map_err(|e| e.to_string()).and_then(|t| shared_strings(&t)) {
            Ok(lines) => found.extend(lines.into_iter().map(|line| format!("crates/dictum/src/{shown}:{line}"))),
            Err(e) => found.push(format!("crates/dictum/src/{shown}: cannot read or parse: {e}")),
        }
    }
    assert!(
        found.is_empty(),
        "These lines build a Str::Shared directly:\n  {}\n\n\
         Build the string with `Text` (crates/dictum/src/engine/frame.rs): `Text::copy(f, s, span)` \
         for a copy, `push_str`/`push` for a string built piece by piece, `reserve` then \
         `write_reserved` for a writer in a lower layer whose length you know first, and \
         `write_with` for one whose length you do not. Each charges \
         max_alloc before the buffer grows. Only {} may build Str::Shared.",
        found.join("\n  "),
        OWNERS.iter().map(|(f, why)| format!("{f} ({why})")).collect::<Vec<_>>().join(", ")
    );
}

#[test]
fn the_check_reports_a_built_str_and_ignores_patterns() {
    let text = r#"
        fn built(s: String) -> Value<'static> { Value(Repr::Str(Str::Shared(s.into()))) }
        fn read(v: &Value<'_>) -> bool { matches!(v.0, Repr::Str(Str::Shared(_))) }
        fn parts(xs: Vec<Arc<str>>) -> Vec<Str<'static>> { xs.into_iter().map(Str::Shared).collect() }
    "#;
    assert_eq!(shared_strings(text), Ok(vec![2, 4]));
}

/// The line of each expression that names `Str::Shared` (a call or a function value).
fn shared_strings(text: &str) -> Result<Vec<usize>, String> {
    let file = syn::parse_file(text).map_err(|e| e.to_string())?;
    let mut visitor = SharedStr { lines: Vec::new() };
    visitor.visit_file(&file);
    Ok(visitor.lines)
}

struct SharedStr {
    lines: Vec<usize>,
}

impl<'ast> Visit<'ast> for SharedStr {
    fn visit_expr_path(&mut self, e: &'ast syn::ExprPath) {
        let names: Vec<String> = e.path.segments.iter().map(|s| s.ident.to_string()).collect();
        if names.ends_with(&["Str".to_owned(), "Shared".to_owned()]) {
            use syn::spanned::Spanned;
            self.lines.push(e.span().start().line);
        }
        syn::visit::visit_expr_path(self, e);
    }
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
    files.sort();
}
