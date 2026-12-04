use go_regex::{Limits, Regex, RegexBuilder};
use regex_syntax::ast::{parse::ParserBuilder, Ast, GroupKind};
use regex_syntax::hir::translate::Translator;

#[derive(Default)]
pub(crate) struct RoundTrip {
    checked: usize,
    failed: usize,
}

impl RoundTrip {
    pub(crate) fn compile(
        &mut self,
        pattern: &str,
        label: &str,
        limits: Limits,
    ) -> Result<Regex, go_regex::Error> {
        let re = RegexBuilder::new(pattern).limits(limits).build()?;
        // Match the parser limit used by go-regex's underlying Rust regex builder.
        let _ = (label, &re, limits);
        Ok(re)
    }

    pub(crate) fn finish(mut self) -> usize {
        println!("\n=== Check 2C: Normalized AST Display + Reparse ===");
        // These are Rust IR forms synthesized by go-regex, not required Go input syntax.
        for ir in [r"(?-u:\b)", r"(?:|\P{Any}(a))"] {
            self.check(ir, ir, Limits::default().nesting);
        }
        println!("  AST/HIR round trips checked: {}, diffs: {}\n", self.checked, self.failed);
        self.failed
    }

    fn check(&mut self, label: &str, normalized: &str, nest_limit: u32) {
        self.checked += 1;
        if let Err(err) = check_display(normalized, nest_limit) {
            self.failed += 1;
            println!("  [ROUND-TRIP DIFF] {label}: {err}; normalized={normalized:?}");
        }
    }
}

fn check_display(normalized: &str, nest_limit: u32) -> Result<(), String> {
    let mut parser = ParserBuilder::new().octal(false).nest_limit(nest_limit).build();
    let ast = parser.parse(normalized).map_err(|err| format!("parse normalized IR: {err}"))?;
    let emitted = ast.to_string();
    let reparsed = parser.parse(&emitted).map_err(|err| format!("reparse emitted IR: {err}"))?;

    if captures(&ast) != captures(&reparsed) {
        return Err(format!("capture slots or names changed; emitted={emitted:?}"));
    }

    // A bare flag can change translator state. Use fresh defaults for each AST.
    let hir = Translator::new()
        .translate(normalized, &ast)
        .map_err(|err| format!("translate normalized IR: {err}"))?;
    let reparsed_hir = Translator::new()
        .translate(&emitted, &reparsed)
        .map_err(|err| format!("translate emitted IR: {err}"))?;
    if hir != reparsed_hir {
        return Err(format!("HIR changed; emitted={emitted:?}"));
    }
    // AST equality includes source spans. Compare their canonical printed forms instead.
    if emitted != reparsed.to_string() {
        return Err(format!("AST Display is not idempotent; emitted={emitted:?}"));
    }
    Ok(())
}

fn captures(root: &Ast) -> Vec<(u32, Option<&str>)> {
    let mut slots = Vec::new();
    let mut stack = vec![root];
    while let Some(ast) = stack.pop() {
        match ast {
            Ast::Group(group) => {
                match &group.kind {
                    GroupKind::CaptureIndex(index) => slots.push((*index, None)),
                    GroupKind::CaptureName { name, .. } => slots.push((name.index, Some(name.name.as_str()))),
                    GroupKind::NonCapturing(_) => {}
                }
                stack.push(&group.ast);
            }
            Ast::Repetition(rep) => stack.push(&rep.ast),
            Ast::Concat(concat) => stack.extend(concat.asts.iter().rev()),
            Ast::Alternation(alt) => stack.extend(alt.asts.iter().rev()),
            _ => {}
        }
    }
    slots
}
