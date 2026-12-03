use std::path::PathBuf;

use oxc_allocator::Allocator;
use oxc_ast::ast::{Program, Statement};
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_semantic::SemanticBuilder;
use oxc_span::Span;
use oxc_transformer::{TransformOptions, Transformer};
use qaqh_tool_core::v2::{ErrorDetail, ErrorStage, ToolErrorCode, ToolFailure};

pub const WRAPPER_HEAD: &str = "async function __qaq_main__(tools, state, console) {\n";
pub const WRAPPER_TAIL: &str = "\n}\n";
pub const WRAPPER_HEAD_LINES: u32 = 1;
pub const GUARD_MESSAGE: &str =
    "code must be a single function body; top-level statements outside the wrapped function are rejected";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsSyntaxFailure {
    pub user_line: Option<u32>,
    pub user_column: Option<u32>,
    pub wrapper_line: Option<u32>,
    pub message: String,
    pub help: Option<String>,
}

impl TsSyntaxFailure {
    pub fn into_tool_failure(self) -> ToolFailure {
        let location = match (self.user_line, self.user_column) {
            (Some(line), Some(col)) => format!("line {line}, column {col}"),
            (Some(line), None) => format!("line {line}"),
            _ => "unknown location".to_string(),
        };
        let message = format!("typescript syntax error at {location}: {}", self.message);
        ToolFailure::new(
            ErrorStage::ArgsDecode,
            ToolErrorCode::field_violation(),
            ErrorDetail::FieldViolation {
                field: "code".to_string(),
                reason: message,
            },
        )
        .with_hint(format!(
            "Fix the TypeScript at user line {} and resend run_code.",
            self.user_line
                .map_or_else(|| "unknown".to_string(), |l| l.to_string())
        ))
        .with_cause(format!(
            "wrapper_line={wrapper_line:?} help={help:?}",
            wrapper_line = self.wrapper_line,
            help = self.help,
        ))
    }
}

pub fn wrap_function_body(user_code: &str) -> String {
    format!("{WRAPPER_HEAD}{user_code}{WRAPPER_TAIL}")
}

fn restore_user_position(wrapper_text: &str, span: Span) -> (Option<u32>, Option<u32>, Option<u32>) {
    let offset = span.start as usize;
    let before = wrapper_text.get(..offset).unwrap_or_default();
    let wrapper_line = before.matches('\n').count() as u32 + 1;
    let line_start = before.rfind('\n').map_or(0, |pos| pos + 1);
    let column = (offset - line_start + 1) as u32;
    let user_line = wrapper_line
        .checked_sub(WRAPPER_HEAD_LINES)
        .filter(|l| *l >= 1);
    let user_column = if user_line.is_some() {
        Some(column)
    } else {
        None
    };
    let user_line = user_line.map(|l| l.max(1));
    (user_line, user_column, Some(wrapper_line))
}

fn first_error_span_and_text(
    diagnostics: &oxc_diagnostics::Diagnostics,
) -> Option<(Span, String, Option<String>)> {
    let error = diagnostics
        .clone()
        .into_vec()
        .into_iter()
        .find(|d| d.severity == oxc_diagnostics::Severity::Error)?;
    let span = error
        .labels
        .first()
        .map_or(Span::new(0, 0), |label| label.span());
    Some((
        span,
        error.message.to_string(),
        error.help.as_ref().map(|h| h.to_string()),
    ))
}

pub fn strip_function_body_ts(user_code: &str) -> Result<String, TsSyntaxFailure> {
    let wrapper = wrap_function_body(user_code);
    let guard = TsSyntaxFailure {
        user_line: None,
        user_column: None,
        wrapper_line: None,
        message: GUARD_MESSAGE.to_string(),
        help: Some("submit only the body of an async function (erasable TypeScript)".to_string()),
    };

    let allocator = Allocator::default();
    let source_type = oxc_span::SourceType::default().with_typescript(true);
    let parsed = Parser::new(&allocator, wrapper.as_str(), source_type).parse();
    if parsed.diagnostics.has_errors() {
        let (span, message, help) = first_error_span_and_text(&parsed.diagnostics)
            .unwrap_or((Span::new(0, 0), "typescript parse failed".to_string(), None));
        let (user_line, user_column, wrapper_line) = restore_user_position(&wrapper, span);
        return Err(TsSyntaxFailure {
            user_line,
            user_column,
            wrapper_line,
            message,
            help,
        });
    }

    let mut program: Program<'_> = parsed.program;

    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .with_enum_eval(true)
        .build(&program);
    if semantic.diagnostics.has_errors() {
        let (span, message, help) = first_error_span_and_text(&semantic.diagnostics)
            .unwrap_or((Span::new(0, 0), "semantic analysis failed".to_string(), None));
        let (user_line, user_column, wrapper_line) = restore_user_position(&wrapper, span);
        return Err(TsSyntaxFailure {
            user_line,
            user_column,
            wrapper_line,
            message,
            help,
        });
    }
    let scoping = semantic.semantic.into_scoping();

    let transformer =
        Transformer::new(&allocator, &PathBuf::from("ptc_inline.ts"), &TransformOptions::default());
    let transformed = transformer.build_with_scoping(scoping, &mut program);
    if transformed.diagnostics.has_errors() {
        let (span, message, help) = first_error_span_and_text(&transformed.diagnostics)
            .unwrap_or((Span::new(0, 0), "typescript strip failed".to_string(), None));
        let (user_line, user_column, wrapper_line) = restore_user_position(&wrapper, span);
        return Err(TsSyntaxFailure {
            user_line,
            user_column,
            wrapper_line,
            message,
            help,
        });
    }

    let is_single_function = program.body.len() == 1
        && matches!(program.body.first(), Some(Statement::FunctionDeclaration(_)));
    if !is_single_function {
        return Err(guard);
    }

    let generated = Codegen::new().build(&program);
    Ok(generated.code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syntax_error_restores_user_line_and_maps_to_argsdecode() {
        let user_code = "let a: number = 1;\nconst s: string = \"ok\";\nconst broken = {;\n";
        let failure = strip_function_body_ts(user_code).expect_err("syntax error must fail strip");
        assert_eq!(failure.user_line, Some(3));
        assert_eq!(failure.wrapper_line, Some(4));
        let tool_failure = failure.into_tool_failure();
        assert_eq!(tool_failure.stage, ErrorStage::ArgsDecode);
        assert_eq!(tool_failure.code.as_str(), "field_violation");
    }

    #[test]
    fn strip_erases_annotations_and_downlevels_enum() {
        let user_code = "type Kind = \"a\" | \"b\";\ninterface Shape { w: number }\n\
            enum Color { Red = 1, Green }\nconst w: number = (1 as number) + Color.Red;\n\
            return { w, green: Color.Green };";
        let js = strip_function_body_ts(user_code).expect("erasable TS + enum must strip");
        assert!(!js.contains("number"));
        assert!(!js.contains("interface"));
        assert!(js.contains("Green"));
    }

    #[test]
    fn guard_rejects_top_level_statements_after_early_close() {
        let smuggled = "return 1;\n};\nrequire(\"fs\");";
        let failure = strip_function_body_ts(smuggled).expect_err("top-level smuggle must fail");
        assert_ne!(failure.message, GUARD_MESSAGE);
        assert_eq!(failure.wrapper_line, Some(5));
        assert_eq!(failure.user_line, Some(4));
    }
}
