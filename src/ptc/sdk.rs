use serde_json::Value;

pub struct PtcToolDecl {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn render_key(name: &str) -> String {
    if is_ident(name) {
        name.to_string()
    } else {
        serde_json::to_string(name).unwrap_or_else(|_| format!("\"{name}\""))
    }
}

fn render_type(node: &Value, depth: usize) -> String {
    if depth > 4 {
        return "JsonValue".to_string();
    }
    if let Some(enum_vals) = node.get("enum").and_then(Value::as_array) {
        let parts: Vec<String> = enum_vals
            .iter()
            .filter_map(|v| serde_json::to_string(v).ok())
            .collect();
        if !parts.is_empty() {
            return parts.join(" | ");
        }
    }
    match node.get("type").and_then(Value::as_str) {
        Some("string") => "string".to_string(),
        Some("integer") | Some("number") => "number".to_string(),
        Some("boolean") => "boolean".to_string(),
        Some("null") => "null".to_string(),
        Some("array") => {
            let item_ty = node
                .get("items")
                .map(|item| render_type(item, depth + 1))
                .unwrap_or_else(|| "JsonValue".to_string());
            format!("Array<{item_ty}>")
        }
        Some("object") | None if node.get("properties").is_some() => {
            let props = node
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if props.is_empty() {
                return "Record<string, JsonValue>".to_string();
            }
            let required: Vec<&str> = node
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut keys: Vec<&String> = props.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .filter(|k| k.as_str() != "brief")
                .map(|k| {
                    let opt = if required.contains(&k.as_str()) {
                        ""
                    } else {
                        "?"
                    };
                    let ty = render_type(&props[k], depth + 1);
                    format!("{}{opt}: {ty}", render_key(k))
                })
                .collect();
            if fields.is_empty() {
                "{}".to_string()
            } else {
                format!("{{ {} }}", fields.join("; "))
            }
        }
        _ => "JsonValue".to_string(),
    }
}

pub fn render_ptc_sdk_instructions(tools: &[PtcToolDecl]) -> String {
    let mut sorted: Vec<&PtcToolDecl> = tools.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));

    let mut out = String::from(
        "## Code Mode (PTC) via `run_code`\n\
         Use `run_code` to batch multiple tool calls, loop, filter, and branch on `ToolCallError` in a single MCP turn (cuts round-trips).\n\
         - `code` is the body of `async function __qaq_main__(tools, state, console)` (erasable TypeScript; `return` / `console.log` emit output).\n\
         - Call `await tools.<name>(args)`; independent read-only calls can run concurrently via `Promise.all` / `Promise.allSettled`.\n\
         - `state` persists across turns until `reset: true` or an uncaught error/OOM/timeout (signaled by `state_reset: true`).\n\
         - Failed tool calls reject with `ToolCallError { name: \"ToolCallError\", tool, stage, code, retryable, detail, hint, message }`.\n\
         - `tools.read_image(...)` attaches images directly to the `run_code` MCP response.\n\n\
         ```ts\n\
         type JsonValue = null | boolean | number | string | JsonValue[] | { [key: string]: JsonValue };\n\
         declare class ToolCallError extends Error {\n\
           readonly tool: string;\n\
           readonly stage: string;\n\
           readonly code: string;\n\
           readonly retryable: boolean;\n\
           readonly detail: Record<string, JsonValue>;\n\
           readonly hint?: string;\n\
         }\n\
         declare const state: Record<string, any>;\n\
         declare const tools: {\n",
    );

    for t in sorted {
        let doc = t
            .description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace("*/", "*\\/");
        if !doc.is_empty() {
            out.push_str(&format!("  /** {doc} */\n"));
        }
        let args_ty = render_type(&t.input_schema, 1);
        out.push_str(&format!(
            "  {}: (args: {args_ty}) => Promise<{{ ok: boolean; text: string; [key: string]: JsonValue }}>;\n",
            render_key(&t.name)
        ));
    }

    out.push_str("};\n```\n");
    out
}
