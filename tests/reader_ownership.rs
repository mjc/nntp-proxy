//! Check the full source tree, including new modules, even on a clean checkout.
//! Inspect Rust tokens so formatting, comments, and select! branches cannot hide a read.
use quote::ToTokens;
use std::path::Path;
use syn::visit::{self, Visit};

const COMMAND: &str = "protocol/single_line.rs";
const RESPONSE: &str = "session/multiline_framing.rs";

#[derive(Default)]
struct Audit {
    file: String,
    calls: Vec<String>,
}

fn production(attrs: &[syn::Attribute]) -> bool {
    !attrs.iter().any(|a| {
        a.path().is_ident("cfg")
            && matches!(
                a.meta
                    .to_token_stream()
                    .to_string()
                    .replace(' ', "")
                    .as_str(),
                "cfg(test)"
                    | "cfg(response_contract)"
                    | "cfg(feature=\"framing-bench\")"
                    | "cfg(any(test,feature=\"framing-bench\"))"
                    | "cfg(any(test,response_contract))"
                    | "cfg(all(test,target_os=\"linux\"))"
            )
    })
}

impl Audit {
    fn tree(&mut self, path: &Path) {
        for entry in path.read_dir().unwrap() {
            let path = entry.unwrap().path();
            if path.ends_with("pipeline_worker/tests.rs") || path.ends_with("pipeline_worker/tests")
            {
                continue;
            }
            if path.is_dir() {
                self.tree(&path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                self.file = path
                    .strip_prefix("src")
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let source = std::fs::read_to_string(&path).unwrap();
                self.visit_file(&syn::parse_file(&source).unwrap());
            }
        }
    }

    fn check(&mut self, name: &syn::Ident, body: &syn::Block) {
        let tokens = body.to_token_stream().to_string();
        for op in [
            "read",
            "read_more",
            "read_from",
            "read_exact",
            "read_buf",
            "read_to_end",
            "read_to_string",
            "read_until",
            "read_line",
            "lines",
            "fill_buf",
            "read_next_chunk",
            "try_read",
            "try_read_buf",
            "poll_read",
            "poll_fill_buf",
            "read_from_splice_pipe",
            "read_from_splice_pipe_up_to",
        ] {
            for prefix in [". ", "AsyncReadExt :: ", "AsyncBufReadExt :: "] {
                let needle = format!("{prefix}{op} (");
                for _ in tokens.match_indices(&needle) {
                    self.calls.push(format!("{} {name} {op}", self.file));
                }
            }
        }
        if self.file != COMMAND && self.file != RESPONSE {
            let flat = tokens.replace(' ', "");
            for needle in [
                r"b'\n'",
                r"b'\r'",
                r#"b"\r\n""#,
                r#"b".\r\n""#,
                r#"b"\r\n.\r\n""#,
            ] {
                for _ in flat.match_indices(needle) {
                    self.calls.push(format!("{} {name} {needle}", self.file));
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Audit {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if production(&node.attrs) {
            visit::visit_item_mod(self, node);
        }
    }
    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if production(&node.attrs) {
            visit::visit_item_impl(self, node);
        }
    }
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if production(&node.attrs) {
            self.check(&node.sig.ident, &node.block);
        }
    }
    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if production(&node.attrs) {
            self.check(&node.sig.ident, &node.block);
        }
    }
    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if production(&node.attrs)
            && let Some(block) = &node.default
        {
            self.check(&node.sig.ident, block);
        }
    }
}

#[test]
fn only_framers_read_nntp_input() {
    let mut audit = Audit::default();
    audit.tree(Path::new("src"));
    // One entry per call. A second read in a permitted function also fails.
    let expected = include_str!("reader_ownership.txt");
    for line in expected
        .lines()
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
    {
        let (count, key) = line.split_once(' ').unwrap();
        let count = count.parse::<usize>().unwrap();
        let found = audit.calls.iter().filter(|s| *s == key).count();
        assert_eq!(found, count, "changed reader or framing operation in {key}");
        audit.calls.retain(|s| s != key);
    }
    assert!(
        audit.calls.is_empty(),
        "route new reads and framing through the existing framers:\n{}",
        audit.calls.join("\n")
    );
}

#[test]
fn detects_parallel_readers_including_macro_branches() {
    let mut audit = Audit {
        file: "new.rs".into(),
        ..Default::default()
    };
    audit.visit_file(
        &syn::parse_file(
            r#"
        #[cfg(test)] mod tests { fn helper() { stream.read_line(&mut line); } }
        async fn rogue() {
            tokio::select! { n = socket
                .read(&mut bytes) => {} }
            AsyncReadExt::read_exact(&mut socket, &mut bytes).await;
            let end = memchr::memchr(b'\n', &bytes);
        }
    "#,
        )
        .unwrap(),
    );
    assert_eq!(
        audit.calls,
        [
            "new.rs rogue read",
            "new.rs rogue read_exact",
            r"new.rs rogue b'\n'"
        ]
    );
}
