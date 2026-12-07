//! Prompt composition (GUI-02): the embedded registry prompt plus the
//! fixed ISHTAR rules, escaped and size-capped context, and request.
//! Wiring into live chat (`openui` output mode) lands in GUI-06; this
//! module only composes the text.

use ishtar_core::UiContext;

use crate::library::OpenUiContract;

/// Context bytes bound into the prompt (plan GUI-02).
pub const MAX_CONTEXT_BYTES: usize = 16 * 1024;
/// Request bytes bound into the prompt (plan GUI-02).
pub const MAX_REQUEST_BYTES: usize = 8 * 1024;

/// Compose a generation prompt from the embedded registry prompt.
pub fn compose_prompt(request: &str, context: &UiContext) -> String {
    compose_with_prompt(OpenUiContract::embedded().prompt, request, context)
}

pub(crate) fn compose_with_prompt(prompt: &str, request: &str, context: &UiContext) -> String {
    format!(
        "{prompt}\n\n\
         <ishtar_rules>\n\
         - Output only OpenUI Lang. No markdown fences, prose, HTML, or JavaScript.\n\
         - Use only components and actions in the registry.\n\
         - Bind data to the provided context; never invent IDs.\n\
         - Backend actions are requests, not assumptions; show pending state.\n\
         - If the request cannot be expressed, output a Callout explaining why.\n\
         </ishtar_rules>\n\n\
         <context>{context}</context>\n\
         <request>{request}</request>",
        context = escape_markup(cap_bytes(context.text(), MAX_CONTEXT_BYTES)),
        request = escape_markup(cap_bytes(request, MAX_REQUEST_BYTES)),
    )
}

/// Truncate to at most `max_bytes` without splitting a UTF-8 scalar.
fn cap_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Escape markup-significant characters so context/request text cannot
/// break out of its `<context>`/`<request>` block (prompt-injection
/// hygiene per the plan's escaping tests). `&` first is handled by the
/// single left-to-right pass.
fn escape_markup(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

impl OpenUiContract {
    /// Compose a generation prompt from this contract's registry prompt.
    pub fn compose_prompt(&self, request: &str, context: &UiContext) -> String {
        compose_with_prompt(self.prompt, request, context)
    }
}
