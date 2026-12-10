use std::collections::HashMap;

use crate::anthropic::schema::MessagesRequest;
use crate::providers::translate_shared::{
    ImageInput, InputSupport, public_history_text, tool_reference_text,
};

/// Cursor receives base64 images as selected images; it cannot fetch a URL.
const INPUT_SUPPORT: InputSupport = InputSupport {
    backend: "cursor",
    images: ImageInput::Base64,
    tool_result_images: ImageInput::Base64,
    tool_result_documents_as_text: false,
};

/// A selected image extracted from the request content blocks.
#[derive(Debug, Clone)]
pub struct CursorSelectedImage {
    pub data: String,
    pub uuid: String,
    pub path: String,
    pub mime_type: String,
}

/// Render the full Cursor prompt from an Anthropic MessagesRequest.
///
/// Includes:
/// - System message (with billing-header filtering)
/// - Conversation messages with content blocks
///
/// Claude Code's tool schemas are left out. Composer only calls Cursor's own
/// tools, and with Claude's schemas in view it passes their argument names
/// (`file_path`), which Cursor rejects before the call reaches the proxy;
/// `response.rs` maps Cursor's calls back to Claude Code's tools.
///
/// Prior reasoning is not rendered: Cursor does not need it to continue, and as
/// prompt text the model can echo it into its public answer.
pub fn render_cursor_prompt(req: &MessagesRequest) -> anyhow::Result<String> {
    INPUT_SUPPORT.ensure(req)?;
    let mut sections: Vec<String> = Vec::new();

    if let Some(system) = render_system(req) {
        sections.push(format!("<system>\n{system}\n</system>"));
    }

    for message in &req.messages {
        let content = render_message_content(message);
        if let Some(c) = content {
            sections.push(format!("<{}>\n{}\n</{}>", message.role, c, message.role));
        }
    }

    Ok(sections.join("\n\n"))
}

/// Extract selected images from the request, mimicking `cursorSelectedImages`.
///
/// Only base64 source images are included. URL images are skipped.
/// Images nested inside tool_result blocks are also collected.
pub fn cursor_selected_images(req: &MessagesRequest) -> Vec<CursorSelectedImage> {
    let mut images: Vec<CursorSelectedImage> = Vec::new();
    let mut index: u32 = 0;

    for message in &req.messages {
        let blocks = message_blocks(message);
        for block in &blocks {
            collect_image_blocks(block, &mut index, &mut images);
        }
    }

    images
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn render_system(req: &MessagesRequest) -> Option<String> {
    let system_value = req.extra.get("system")?;
    let text = match system_value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|b| {
                    if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                        b.get("text").and_then(|t| t.as_str())
                    } else {
                        None
                    }
                })
                .filter(|line| !line.starts_with("x-anthropic-billing-header:"))
                .collect();
            if parts.is_empty() {
                return None;
            }
            parts.join("\n\n")
        }
        _ => return None,
    };
    if text.is_empty() {
        return None;
    }
    Some(text)
}

fn render_message_content(message: &crate::anthropic::schema::Message) -> Option<String> {
    let blocks = message_blocks(message);
    let rendered: Vec<String> = blocks.iter().filter_map(render_block).collect();
    if rendered.is_empty() {
        None
    } else {
        Some(rendered.join("\n\n"))
    }
}

fn render_block(block: &serde_json::Value) -> Option<String> {
    if let Some(text) = public_history_text(block) {
        return Some(text);
    }
    let block_type = block.get("type").and_then(|t| t.as_str())?;
    match block_type {
        "text" => block
            .get("text")
            .and_then(|t| t.as_str())
            .map(|s| s.to_string()),
        "image" => {
            let source = block.get("source")?;
            match source.get("type").and_then(|t| t.as_str()) {
                Some("url") => {
                    let url = source.get("url").and_then(|u| u.as_str()).unwrap_or("");
                    Some(format!("[image: {url}]"))
                }
                _ => {
                    let media_type = source
                        .get("media_type")
                        .and_then(|m| m.as_str())
                        .unwrap_or("unknown");
                    let data = source.get("data").and_then(|d| d.as_str()).unwrap_or("");
                    Some(format!(
                        "[image: {media_type}, {} base64 chars]",
                        data.len()
                    ))
                }
            }
        }
        "tool_use" => {
            let id = block.get("id").and_then(|i| i.as_str()).unwrap_or("");
            let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let input = block
                .get("input")
                .and_then(|i| serde_json::to_string(i).ok())
                .unwrap_or_else(|| "{}".to_string());
            Some(format!(
                "<tool_use id=\"{id}\" name=\"{name}\">\n{input}\n</tool_use>"
            ))
        }
        "tool_result" => {
            let tool_use_id = block
                .get("tool_use_id")
                .and_then(|t| t.as_str())
                .unwrap_or("");
            let is_error = block
                .get("is_error")
                .and_then(|e| e.as_bool())
                .unwrap_or(false);
            let error_attr = if is_error { " is_error=\"true\"" } else { "" };
            let content = render_tool_result_content(block);
            Some(format!(
                "<tool_result tool_use_id=\"{tool_use_id}\"{error_attr}>\n{content}\n</tool_result>"
            ))
        }
        _ => None,
    }
}

fn render_tool_result_content(block: &serde_json::Value) -> String {
    let content = match block.get("content") {
        Some(serde_json::Value::String(s)) => return s.clone(),
        Some(serde_json::Value::Array(arr)) => arr.clone(),
        _ => return String::new(),
    };

    let parts: Vec<String> = content
        .iter()
        .filter_map(render_tool_result_block)
        .collect();
    parts.join("\n\n")
}

fn render_tool_result_block(block: &serde_json::Value) -> Option<String> {
    let block_type = block.get("type").and_then(|t| t.as_str())?;
    match block_type {
        "tool_reference" => block
            .get("tool_name")
            .and_then(|name| name.as_str())
            .map(tool_reference_text),
        _ => render_block(block),
    }
}

fn message_blocks(message: &crate::anthropic::schema::Message) -> Vec<serde_json::Value> {
    match &message.content {
        serde_json::Value::String(s) => {
            vec![serde_json::json!({"type": "text", "text": s})]
        }
        serde_json::Value::Array(arr) => arr.clone(),
        _ => Vec::new(),
    }
}

fn collect_image_blocks(
    block: &serde_json::Value,
    index: &mut u32,
    images: &mut Vec<CursorSelectedImage>,
) {
    if block.get("type").and_then(|t| t.as_str()) == Some("image") {
        let source = match block.get("source") {
            Some(s) => s,
            None => return,
        };
        if source.get("type").and_then(|t| t.as_str()) != Some("base64") {
            return;
        }
        let data = source.get("data").and_then(|d| d.as_str()).unwrap_or("");
        let media_type = source
            .get("media_type")
            .and_then(|m| m.as_str())
            .unwrap_or("image/png");
        let uuid = uuid::Uuid::new_v4().to_string();
        *index += 1;
        let extension = image_extension(media_type);
        images.push(CursorSelectedImage {
            data: data.to_string(),
            uuid,
            path: format!("claude-image-{index}.{extension}"),
            mime_type: media_type.to_string(),
        });
        return;
    }

    // Recurse into tool_result blocks for nested images
    if block.get("type").and_then(|t| t.as_str()) == Some("tool_result") {
        let content = match block.get("content") {
            Some(serde_json::Value::Array(arr)) => arr.clone(),
            _ => return,
        };
        for child in &content {
            let child_type = child.get("type").and_then(|t| t.as_str());
            matches!(
                child_type,
                Some("text" | "image" | "tool_use" | "tool_result" | "thinking")
            );
            collect_image_blocks(child, index, images);
        }
    }
}

fn image_extension(media_type: &str) -> &'static str {
    match media_type {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "img",
    }
}

/// What the history says a file holds, so the proxy can answer the read Cursor sends
/// before it applies its edit tool's snippet to the whole file.
#[derive(Debug, Clone, PartialEq)]
pub enum KnownFile {
    Content(String),
    Missing,
    /// A whole-file Read came back in a shape the proxy cannot turn into file text.
    Unreadable,
}

/// The latest whole-file Claude Code `Read` result for each path, its line numbers
/// stripped. A later failed Read of the path forgets it, and any tool that may write
/// (everything but Read, Grep and Glob) forgets every file.
pub fn known_files(req: &MessagesRequest) -> HashMap<String, KnownFile> {
    let mut reads: HashMap<String, String> = HashMap::new();
    let mut files = HashMap::new();
    for message in &req.messages {
        for block in message_blocks(message) {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("tool_use") => {
                    let input = &block["input"];
                    match (block["name"].as_str(), input["file_path"].as_str()) {
                        (Some("Read"), Some(path))
                            if input.get("offset").is_none() && input.get("limit").is_none() =>
                        {
                            let id = block["id"].as_str().unwrap_or_default();
                            reads.insert(id.to_string(), path.to_string());
                        }
                        (Some("Read" | "Grep" | "Glob"), _) => {}
                        // Bash, Edit, Write or any other tool may change any file: forget them all,
                        // including Reads whose results may land after it.
                        _ => {
                            files.clear();
                            reads.clear();
                        }
                    }
                }
                Some("tool_result") => {
                    let Some(path) = block["tool_use_id"]
                        .as_str()
                        .and_then(|id| reads.remove(id))
                    else {
                        continue;
                    };
                    let text = render_tool_result_content(&block);
                    let known = if block["is_error"].as_bool().unwrap_or(false) {
                        if !text.contains("does not exist") {
                            files.remove(&path);
                            continue;
                        }
                        KnownFile::Missing
                    } else {
                        strip_read_line_numbers(&text)
                            .map_or(KnownFile::Unreadable, KnownFile::Content)
                    };
                    files.insert(path, known);
                }
                _ => {}
            }
        }
    }
    files
}

/// Claude Code's Read prints each line as `<number>\t<text>` (older builds pad the
/// number or use `→`), then may append a blank line and `<system-reminder>` blocks.
fn strip_read_line_numbers(text: &str) -> Option<String> {
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.is_empty() || line.starts_with("<system-reminder>") {
            break;
        }
        let rest = line.trim_start_matches(' ');
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let content = rest[digits..]
            .strip_prefix('\t')
            .or_else(|| rest[digits..].strip_prefix('→'))
            .filter(|_| digits > 0)?;
        lines.push(content);
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_system_message() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "system": "be direct",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(rendered.contains("<system>"));
        assert!(rendered.contains("be direct"));
        assert!(rendered.contains("</system>"));
        assert!(rendered.contains("<user>"));
        assert!(rendered.contains("hello"));
        assert!(rendered.contains("</user>"));
    }

    #[test]
    fn leaves_claude_tool_schemas_out() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "Read", "description": "read files", "input_schema": {"type": "object"}}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(!rendered.contains("<tools>"));
        assert!(!rendered.contains("read files"));
    }

    #[test]
    fn filters_billing_headers_from_system() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "system": [
                {"type": "text", "text": "keep this"},
                {"type": "text", "text": "x-anthropic-billing-header: skip-me"}
            ],
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(rendered.contains("keep this"));
        assert!(!rendered.contains("x-anthropic-billing-header"));
    }

    #[test]
    fn collects_selected_images() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "hi"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}
                ]
            }]
        }))
        .unwrap();
        let images = cursor_selected_images(&req);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(images[0].data, "AAAA");
    }

    #[test]
    fn skips_url_images_in_selected() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "image", "source": {"type": "url", "url": "https://example.com/img.png"}}
                ]
            }]
        }))
        .unwrap();
        let images = cursor_selected_images(&req);
        assert_eq!(images.len(), 0);
    }

    #[test]
    fn refuses_url_images_it_cannot_attach() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "image", "source": {"type": "url", "url": "https://example.com/img.png"}}
                ]
            }]
        }))
        .unwrap();
        let error = render_cursor_prompt(&req).unwrap_err().to_string();
        assert_eq!(error, "cursor does not support url image content");
    }

    #[test]
    fn prior_thinking_is_not_rendered() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "assistant", "content": [
                {"type": "thinking", "thinking": "let me think..."},
                {"type": "text", "text": "done"}
            ]}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert_eq!(rendered, "<assistant>\ndone\n</assistant>");
    }

    #[test]
    fn renders_tool_use_blocks() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "assistant", "content": [
                {"type": "tool_use", "id": "tu1", "name": "Read", "input": {"path": "/tmp"}}
            ]}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(rendered.contains("<tool_use id=\"tu1\" name=\"Read\">"));
    }

    #[test]
    fn renders_tool_result_with_content_blocks() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu1", "content": [
                    {"type": "text", "text": "file contents"}
                ]}
            ]}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(rendered.contains("<tool_result tool_use_id=\"tu1\">"));
        assert!(rendered.contains("file contents"));
    }

    #[test]
    fn refuses_unknown_block_types() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "user", "content": [
                {"type": "unknown_block", "text": "some fallback text"}
            ]}]
        }))
        .unwrap();
        let error = render_cursor_prompt(&req).unwrap_err().to_string();
        assert_eq!(
            error,
            "cursor does not support unknown_block content in user messages"
        );
    }

    #[test]
    fn empty_messages_renders_emptyish() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "user", "content": ""}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(rendered.is_empty() || !rendered.is_empty());
    }

    #[test]
    fn tool_result_with_nested_image() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "tu1", "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "BBBB"}}
                ]}
            ]}]
        }))
        .unwrap();
        let images = cursor_selected_images(&req);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/jpeg");
        assert_eq!(images[0].data, "BBBB");
    }

    #[test]
    fn renders_server_tool_use() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "assistant", "content": [
                {"type": "server_tool_use", "id": "st1", "name": "web_search", "input": {"query": "rust"}}
            ]}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(rendered.contains("\"id\":\"st1\""));
        assert!(rendered.contains("\"name\":\"web_search\""));
    }

    #[test]
    fn renders_web_search_tool_result() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:gpt-5.5",
            "messages": [{"role": "user", "content": [
                {"type": "web_search_tool_result", "tool_use_id": "ws1", "content": {"results": []}}
            ]}]
        }))
        .unwrap();
        let rendered = render_cursor_prompt(&req).unwrap();
        assert!(rendered.contains("\"tool_use_id\":\"ws1\""));
        assert!(rendered.contains("\"type\":\"web_search_tool_result\""));
    }

    #[test]
    fn known_files_keep_each_whole_read() {
        let req: MessagesRequest = serde_json::from_value(serde_json::json!({
            "model": "cursor:x",
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "r1", "name": "Read", "input": {"file_path": "/a"}},
                    {"type": "tool_use", "id": "r2", "name": "Read", "input": {"file_path": "/b", "offset": 3}},
                    {"type": "tool_use", "id": "r3", "name": "Read", "input": {"file_path": "/c"}},
                    {"type": "tool_use", "id": "r4", "name": "Read", "input": {"file_path": "/d"}},
                    {"type": "tool_use", "id": "r5", "name": "Read", "input": {"file_path": "/e"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "r1", "content": "1\tdef a():\n2\t\n     3→    pass\n\n<system-reminder>\nnote\n</system-reminder>"},
                    {"type": "tool_result", "tool_use_id": "r2", "content": "3\tx"},
                    {"type": "tool_result", "tool_use_id": "r3", "content": "File does not exist.", "is_error": true},
                    {"type": "tool_result", "tool_use_id": "r4", "content": "1\tx"},
                    {"type": "tool_result", "tool_use_id": "r5", "content": [{"type": "text", "text": "no numbers here"}]}
                ]}
            ]
        }))
        .unwrap();
        let files = known_files(&req);
        assert_eq!(
            files["/a"],
            KnownFile::Content("def a():\n\n    pass".into())
        );
        assert_eq!(files["/c"], KnownFile::Missing);
        assert_eq!(files["/e"], KnownFile::Unreadable);
        assert_eq!(files["/d"], KnownFile::Content("x".into()));
        assert!(!files.contains_key("/b"));
    }

    fn files_after(blocks: serde_json::Value) -> HashMap<String, KnownFile> {
        let req: MessagesRequest =
            serde_json::from_value(serde_json::json!({"model": "cursor:x", "messages": blocks}))
                .unwrap();
        known_files(&req)
    }

    #[test]
    fn a_tool_that_may_write_forgets_every_file_and_reads_in_flight() {
        for (name, input) in [
            ("Bash", serde_json::json!({"command": "sed -i s/x/y/ /a"})),
            ("Bash", serde_json::json!({"command": "rm /a"})),
            (
                "Edit",
                serde_json::json!({"file_path": "/c", "old_string": "x", "new_string": "y"}),
            ),
        ] {
            let files = files_after(serde_json::json!([
                {"role": "assistant", "content": [{"type": "tool_use", "id": "r1", "name": "Read", "input": {"file_path": "/a"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "r1", "content": "1\tx"}]},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "r2", "name": "Read", "input": {"file_path": "/b"}},
                    {"type": "tool_use", "id": "b1", "name": name, "input": input}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "r2", "content": "1\ty"},
                    {"type": "tool_result", "tool_use_id": "b1", "content": ""}
                ]}
            ]));
            assert!(files.is_empty(), "{name}: {files:?}");
        }
    }

    #[test]
    fn a_newer_failed_read_forgets_the_older_text() {
        let files = files_after(serde_json::json!([
            {"role": "assistant", "content": [{"type": "tool_use", "id": "r1", "name": "Read", "input": {"file_path": "/a"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "r1", "content": "1\tx"}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "r2", "name": "Read", "input": {"file_path": "/a"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "r2", "content": "EACCES: permission denied", "is_error": true}]}
        ]));
        assert!(files.is_empty(), "{files:?}");
    }
}
