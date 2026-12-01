// The chat, whoever answers it: the conversation, the system prompt, and which
// provider a turn goes to. Each provider's own wire format lives in its module:
// claude.rs (Anthropic), openai_compat.rs (OpenAI, Google AI, OpenRouter) and
// local_chat.rs (Ollama, LM Studio, any OpenAI-compatible server).
//
// API keys never leave the credential store and file bytes never cross the IPC
// boundary: the island sends the question and gets the answer's text back.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::AppHandle;

use crate::settings::Settings;
use crate::{claude, cli_relay, local_chat, openai_compat, secrets};

pub const ANTHROPIC: &str = "anthropic";

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ChatContext {
    File { name: String, path: String },
    Window { app_name: String, title: String, url: Option<String> },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatReply {
    pub text: String,
}

/// A model a provider offers, for the picker in the chat view.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub label: String,
}

// ── Conversation ──────────────────────────────────────────────────────────────

/// The conversation is kept twice: in the wire format of the provider that
/// answered last (Claude's carries web search blocks no other provider would
/// understand), and as plain text turns. Switching provider mid-conversation
/// rebuilds the history from the plain turns, so nothing in one provider's
/// format is ever sent to another.
#[derive(Default)]
pub struct Chat {
    inner: Mutex<Conversation>,
    /// Where the plain turns are kept between runs. Only the main chat has one:
    /// the phone's chat stays in memory.
    file: Option<std::path::PathBuf>,
}

/// Every turn stays on disk: the main chat never forgets (Arthur, 30/11/2026: "it should always
/// remember everything, stored locally"). What goes to the model is the newest turns up to this
/// many characters (about 50k tokens), whole turns only; older ones stay in the file, and what the
/// user asked to keep for good lives in the memory file (`[[remember: …]]`), sent every turn.
const HISTORY_BUDGET_CHARS: usize = 200_000;

fn history_file() -> std::path::PathBuf {
    crate::settings::local_dir().join("chat-history.json")
}

/// Where "New chat" starts the window's thread: the turns before it are still remembered.
fn view_file(history: &std::path::Path) -> std::path::PathBuf {
    history.with_file_name("chat-view.txt")
}

fn memory_file() -> std::path::PathBuf {
    crate::settings::local_dir().join("mochi-memory.txt")
}

/// The most the memory file sends with each turn.
const MEMORY_MAX_CHARS: usize = 12_000;

const MEMORY_HOWTO: &str = "You have a permanent memory on this computer. When the user tells you to remember something, \
or how to behave from now on (a role, a style, a rule, a fact about them), add one line at the very end of your answer: \
[[remember: the thing to keep, in one short sentence]]. It is saved for good and given back to you in every future conversation, \
even after a restart; the user never sees that line. Use it only for what should last.";

/// The `[[remember: …]]` lines of an answer: (the answer without them, what to keep).
pub fn split_memories(answer: &str) -> (String, Vec<String>) {
    let mut kept = Vec::new();
    let mut out = String::with_capacity(answer.len());
    let mut rest = answer;
    while let Some(start) = rest.find("[[remember:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "[[remember:".len()..];
        match after.find("]]") {
            Some(end) => {
                let note = after[..end].trim();
                if !note.is_empty() {
                    kept.push(note.to_string());
                }
                rest = &after[end + 2..];
            }
            // Still streaming, or never closed: hidden all the same.
            None => {
                rest = "";
            }
        }
    }
    out.push_str(rest);
    (out.trim_end().to_string(), kept)
}

fn save_memories(notes: &[String]) {
    if notes.is_empty() {
        return;
    }
    let file = memory_file();
    if let Some(dir) = file.parent() {
        if crate::platform::ensure_private_dir(dir).is_err() {
            return;
        }
    }
    let mut text = std::fs::read_to_string(&file).unwrap_or_default();
    for n in notes {
        let line = format!("- {}", n.replace('\n', " "));
        if !text.lines().any(|l| l.trim() == line.trim()) {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&line);
            text.push('\n');
        }
    }
    let _ = std::fs::write(&file, text);
    crate::log::line(format!("chat: {} note(s) kept in the Mochi memory", notes.len()));
}

/// What the user asked Mochi to keep, newest last; the newest win when it is too long.
fn memories() -> Option<String> {
    let raw = std::fs::read_to_string(memory_file()).ok()?;
    let text = raw.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return None;
    }
    let skip = text.chars().count().saturating_sub(MEMORY_MAX_CHARS);
    Some(text.chars().skip(skip).collect())
}

fn with_memory(base: String, notes: Option<String>) -> String {
    let mut p = format!("{base}\n\n{MEMORY_HOWTO}");
    if let Some(n) = notes {
        p.push_str("\n\nWhat you keep in your permanent memory (follow it):\n");
        p.push_str(&n);
    }
    p
}

/// The newest whole turns that fit the budget.
fn within_budget(history: &[Value]) -> Vec<Value> {
    let mut used = 0;
    let mut start = history.len();
    while start >= 2 {
        let size: usize = history[start - 2..start].iter().map(|v| v.to_string().len()).sum();
        if used + size > HISTORY_BUDGET_CHARS {
            break;
        }
        used += size;
        start -= 2;
    }
    history[start..].to_vec()
}

/// The turns saved by an earlier run. Anything that doesn't look exactly like
/// plain user/assistant text is dropped whole rather than half-trusted.
fn load_plain(file: &std::path::Path) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(file) else { return Vec::new() };
    let Ok(turns) = serde_json::from_str::<Vec<Value>>(&text) else { return Vec::new() };
    let valid = turns.iter().enumerate().all(|(i, t)| {
        let want = if i % 2 == 0 { "user" } else { "assistant" };
        t["role"] == want && t["content"].is_string()
    });
    if valid && turns.len() % 2 == 0 { turns } else { Vec::new() }
}

fn save_plain(file: &std::path::Path, plain: &[Value]) {
    let Some(dir) = file.parent() else { return };
    if crate::platform::ensure_private_dir(dir).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_string(plain) else { return };
    let tmp = file.with_extension("json.tmp");
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(&tmp, file);
    }
}

/// Starter file for the user's standing instructions. Lines starting with `#`
/// are notes to the user and never reach the model.
const INSTRUCTIONS_TEMPLATE: &str = "# Suas instruções permanentes para o Mochi.\n\
# Tudo o que você escrever aqui (fora estas linhas que começam com #) é\n\
# acrescentado ao final das instruções do Mochi em TODA conversa.\n\
# Salve o arquivo e comece um chat novo para valer.\n\
#\n\
# Exemplo (apague o # para usar):\n\
# Fale sempre em português do Brasil, de forma direta e curta.\n";

fn instructions_file() -> std::path::PathBuf {
    crate::settings::local_dir().join("custom-instructions.txt")
}

/// Creates the starter file once, so the user has something to open and edit.
fn ensure_instructions_file() {
    let file = instructions_file();
    if file.exists() {
        return;
    }
    if let Some(dir) = file.parent() {
        if crate::platform::ensure_private_dir(dir).is_err() {
            return;
        }
    }
    let _ = std::fs::write(&file, INSTRUCTIONS_TEMPLATE);
}

/// The user's instructions without the `#` note lines, or None when empty.
fn custom_instructions() -> Option<String> {
    let raw = std::fs::read_to_string(instructions_file()).ok()?;
    let kept: Vec<&str> = raw
        .trim_start_matches('\u{feff}')
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    let text = kept.join("\n");
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.chars().take(8000).collect())
    }
}

fn with_instructions(base: String, custom: Option<String>) -> String {
    match custom {
        Some(c) => format!("{base}\n\nThe user's own standing instructions. Follow them:\n{c}"),
        None => base,
    }
}

#[derive(Default)]
struct Conversation {
    /// Bumped by every reset, so an answer that lands after "New chat" is dropped.
    epoch: u64,
    /// The provider `native` belongs to.
    owner: Option<String>,
    native: Vec<Value>,
    /// `{"role", "content": text}` turns, the same whoever answered.
    plain: Vec<Value>,
    /// Where the window's thread starts ("New chat"); the turns before it are still sent.
    view_from: usize,
}

/// What a provider needs to build one turn.
pub struct Turn {
    epoch: u64,
    provider: String,
    /// No earlier turn: the file or window context rides along with this one.
    pub first: bool,
    /// The earlier turns, in this provider's format.
    pub history: Vec<Value>,
}

impl Chat {
    /// The main chat: remembers its turns across restarts.
    pub fn persistent() -> Self {
        ensure_instructions_file();
        let file = history_file();
        let plain = load_plain(&file);
        let view_from = std::fs::read_to_string(view_file(&file))
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.min(plain.len()) / 2 * 2)
            .unwrap_or(0);
        Chat { inner: Mutex::new(Conversation { plain, view_from, ..Default::default() }), file: Some(file) }
    }

    /// The turns of the window's thread, for the chat window to show again.
    pub fn plain_turns(&self) -> Vec<Value> {
        let c = self.inner.lock().unwrap();
        c.plain[c.view_from.min(c.plain.len())..].to_vec()
    }

    /// "New chat". The main chat only starts a new thread on screen: everything said before is
    /// still remembered (it used to delete the whole history). The phone's chat, in memory only,
    /// starts from nothing.
    pub fn reset(&self) {
        let mut c = self.inner.lock().unwrap();
        let epoch = c.epoch + 1;
        match &self.file {
            Some(file) => {
                let plain = std::mem::take(&mut c.plain);
                let view_from = plain.len();
                *c = Conversation { epoch, plain, view_from, ..Default::default() };
                let _ = std::fs::write(view_file(file), view_from.to_string());
            }
            None => *c = Conversation { epoch, ..Default::default() },
        }
    }

    /// Starts a turn with `provider`, converting the history if another
    /// provider answered the previous turns.
    pub fn begin(&self, provider: &str) -> Turn {
        let mut c = self.inner.lock().unwrap();
        if c.owner.as_deref() != Some(provider) {
            c.native = c.plain.clone();
            c.owner = Some(provider.to_string());
        }
        Turn {
            epoch: c.epoch,
            provider: provider.to_string(),
            first: c.plain.len() <= c.view_from,
            history: within_budget(&c.native),
        }
    }

    /// Records a finished turn: the user message and the answer in the
    /// provider's format, and their plain text. Only a successful turn is
    /// recorded, so the history always matches what the model saw. The `[[remember: …]]` lines
    /// go to the permanent memory; the answer without them comes back, for the window to show.
    pub fn commit(&self, turn: &Turn, user: Value, assistant: Value, user_text: &str, answer: &str) -> String {
        let (shown, notes) = split_memories(answer);
        let mut c = self.inner.lock().unwrap();
        if c.epoch != turn.epoch || c.owner.as_deref() != Some(turn.provider.as_str()) {
            return shown;
        }
        save_memories(&notes);
        c.native.push(user);
        c.native.push(assistant);
        c.plain.push(json!({ "role": "user", "content": user_text }));
        c.plain.push(json!({ "role": "assistant", "content": shown.clone() }));
        if let Some(file) = &self.file {
            save_plain(file, &c.plain);
        }
        shown
    }
}

// ── System prompt ─────────────────────────────────────────────────────────────

/// Mochi's instructions. Greets the user by their first name when the account
/// has one worth using (identity.rs), and only claims web search where the
/// provider runs it (Claude).
pub fn system_prompt(web_search: bool) -> String {
    let base = system_prompt_for(crate::identity::first_name(), web_search);
    // The chat's Mail switch is on for this turn: how to write a mail plan.
    let base = if crate::mail::MAIL_TURN.load(std::sync::atomic::Ordering::Relaxed) {
        base + crate::mail::plan::INSTRUCTIONS
    } else {
        base
    };
    let base = with_memory(base, memories());
    // The user's own standing instructions come last, read fresh every turn.
    with_instructions(base, custom_instructions())
}

fn system_prompt_for(first_name: Option<&str>, web_search: bool) -> String {
    let opening = match first_name {
        Some(name) => format!("You are Mochi, {name}'s personal AI assistant living at the top of their screen."),
        None => "You are Mochi, a personal AI assistant living at the top of the user's screen.".to_string(),
    };
    let abilities = if web_search {
        "You have web search access and can help with absolutely anything — research, coding, finding places, recommendations, tasks, questions."
    } else {
        "You can help with absolutely anything — research, coding, recommendations, tasks, questions. You have no web access: say so when something needs current information."
    };
    format!(
        "{opening} {abilities} \
Respond in the user's language. Be thorough and complete — use as much detail as the task requires. \
Use light Markdown when it helps: short paragraphs, bullet lists, **bold**, `inline code` and fenced code blocks. Avoid tables and big headings: the chat window is small."
    )
}

/// The window context line, as ClaudeService.chat() writes it.
pub fn window_line(app_name: &str, title: &str, url: Option<&str>) -> String {
    let mut text = format!("Context — App: {app_name}, Window: {title}");
    if let Some(url) = url {
        text.push_str(&format!(", URL: {url}"));
    }
    text
}

/// The plain-text record of what the user asked, context included.
pub fn plain_question(first: bool, context: Option<&ChatContext>, query: &str) -> String {
    match context.filter(|_| first) {
        Some(ChatContext::File { name, .. }) => format!("File: {name}\n\n{query}"),
        Some(ChatContext::Window { app_name, title, url }) => {
            format!("{}\n\n{query}", window_line(app_name, title, url.as_deref()))
        }
        None => query.to_string(),
    }
}

// ── Which provider ────────────────────────────────────────────────────────────

/// The model chosen for `provider`, or its default.
pub fn model_for(settings: &Settings, provider: &str) -> String {
    if provider == ANTHROPIC {
        let m = settings.model.trim();
        return if m.is_empty() { claude::DEFAULT_MODEL.to_string() } else { m.to_string() };
    }
    settings
        .chat_models
        .get(provider)
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .or_else(|| openai_compat::provider(provider).map(|p| p.default_model.to_string()))
        .unwrap_or_default()
}

/// A file rides along only if it is one of Coucou's own copies of a dropped
/// file (files.rs puts them in the inbox). The page names the path, so without
/// this any file the user can read could be sent to a chat provider.
fn checked_context(context: ChatContext) -> Result<ChatContext, String> {
    match context {
        ChatContext::File { name, path } => {
            let inbox = crate::files::inbox_dir();
            if !is_inside(&inbox, std::path::Path::new(&path)) {
                return Err(crate::i18n::t("Only a file dropped on the island can be sent with a question."));
            }
            Ok(ChatContext::File { name, path })
        }
        other => Ok(other),
    }
}

/// True when `path` is a regular file directly inside `dir`, both resolved
/// (no `..`, no symlink pointing out of it).
fn is_inside(dir: &std::path::Path, path: &std::path::Path) -> bool {
    let (Ok(dir), Ok(file)) = (dir.canonicalize(), path.canonicalize()) else { return false };
    file.parent() == Some(dir.as_path())
        && std::fs::symlink_metadata(&file).map(|m| m.is_file()).unwrap_or(false)
}

/// One chat turn with the provider chosen in the settings.
pub async fn send(
    app: &AppHandle,
    chat: &Chat,
    settings: &Settings,
    query: String,
    context: Option<ChatContext>,
) -> Result<ChatReply, String> {
    let context = context.map(checked_context).transpose()?;
    let provider = settings.chat_provider.as_str();
    let model = model_for(settings, provider);
    if cli_relay::uses_subscription(settings, provider) {
        return cli_relay::send(chat, provider, &model, query, context).await;
    }
    if provider == ANTHROPIC || provider.is_empty() {
        return claude::send(chat, &model, query, context).await;
    }
    if let Some(p) = openai_compat::provider(provider) {
        return openai_compat::send(chat, p, &model, query, context).await;
    }
    if let Some(server) = local_chat::server(settings, provider) {
        return local_chat::send(app, chat, &server, &model, query, context).await;
    }
    Err(format!("Unknown chat provider: {provider}"))
}

/// One turn of the phone's conversation (phone_link/chat_backend.rs): the same providers as
/// [`send`], with no file or window context and no `AppHandle`. `on_delta` gets the streamed
/// text so far, which only the model servers produce; the cloud providers answer all at once.
pub async fn send_for_phone(
    settings: &Settings,
    chat: &Chat,
    provider: &str,
    model: &str,
    query: String,
    on_delta: impl FnMut(String),
) -> Result<ChatReply, String> {
    if cli_relay::uses_subscription(settings, provider) {
        return cli_relay::send(chat, provider, model, query, None).await;
    }
    if provider == ANTHROPIC {
        return claude::send(chat, model, query, None).await;
    }
    if let Some(p) = openai_compat::provider(provider) {
        return openai_compat::send(chat, p, model, query, None).await;
    }
    if let Some(server) = local_chat::server(settings, provider) {
        return local_chat::send_with(chat, &server, model, query, None, on_delta).await;
    }
    Err(format!("Unknown chat provider: {provider}"))
}

/// The models `provider` offers. Asked only when the user opens the picker on
/// that provider, and only once it has a key (or, for a local server, an
/// address): nothing is sent anywhere before that.
pub async fn models(settings: &Settings, provider: &str) -> Result<Vec<ModelInfo>, String> {
    let no_key = || crate::i18n::t("No API key — add it in Settings.");
    if cli_relay::uses_subscription(settings, provider) {
        return Ok(cli_relay::models(provider));
    }
    if provider == ANTHROPIC {
        return claude::available_models().await;
    }
    if let Some(p) = openai_compat::provider(provider) {
        let key = secrets::get(p.key).ok_or_else(no_key)?;
        return openai_compat::models(p, &key).await;
    }
    if let Some(server) = local_chat::server(settings, provider) {
        return local_chat::models(&server).await;
    }
    Err(format!("Unknown chat provider: {provider}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_texts(history: &[Value]) -> Vec<(String, Value)> {
        history
            .iter()
            .map(|m| (m["role"].as_str().unwrap().to_string(), m["content"].clone()))
            .collect()
    }

    #[test]
    fn a_turn_is_recorded_only_once_it_succeeds() {
        let chat = Chat::default();
        let t = chat.begin("anthropic");
        assert!(t.first);
        assert!(t.history.is_empty());
        // A failed turn records nothing: the next one is still the first.
        let t = chat.begin("anthropic");
        assert!(t.first);
        chat.commit(&t, json!({"role":"user","content":[{"type":"text","text":"hi"}]}), json!({"role":"assistant","content":[{"type":"text","text":"hello"}]}), "hi", "hello");
        let t = chat.begin("anthropic");
        assert!(!t.first);
        assert_eq!(t.history.len(), 2);
        assert!(t.history[0]["content"].is_array());
    }

    #[test]
    fn switching_provider_never_sends_claude_blocks_to_another_one() {
        let chat = Chat::default();
        let t = chat.begin("anthropic");
        let blocks = json!([
            {"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"x"}},
            {"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[]},
            {"type":"text","text":"Found it."}
        ]);
        chat.commit(&t, json!({"role":"user","content":[{"type":"text","text":"look"}]}), json!({"role":"assistant","content":blocks}), "look", "Found it.");

        let t = chat.begin("openai");
        assert!(!t.first);
        assert_eq!(
            turn_texts(&t.history),
            vec![("user".into(), json!("look")), ("assistant".into(), json!("Found it."))]
        );
        let raw = serde_json::to_string(&t.history).unwrap();
        assert!(!raw.contains("web_search"), "{raw}");

        // And back: Claude gets the plain turns too, including OpenAI's answer.
        chat.commit(&t, json!({"role":"user","content":"more"}), json!({"role":"assistant","content":"Sure."}), "more", "Sure.");
        let t = chat.begin("anthropic");
        assert_eq!(t.history.len(), 4);
        assert_eq!(t.history[3], json!({"role":"assistant","content":"Sure."}));
        assert!(!serde_json::to_string(&t.history).unwrap().contains("web_search"));
    }

    #[test]
    fn an_answer_that_lands_after_a_reset_or_a_switch_is_dropped() {
        let chat = Chat::default();
        let t = chat.begin("openai");
        chat.reset();
        chat.commit(&t, json!({"role":"user","content":"q"}), json!({"role":"assistant","content":"a"}), "q", "a");
        assert!(chat.begin("openai").first);

        let t = chat.begin("openai");
        let _other = chat.begin("google");
        chat.commit(&t, json!({"role":"user","content":"q"}), json!({"role":"assistant","content":"a"}), "q", "a");
        assert!(chat.begin("google").first);
    }

    #[test]
    fn the_prompt_greets_by_first_name_and_claims_web_search_only_for_claude() {
        let p = system_prompt_for(Some("Louis"), true);
        assert!(p.starts_with("You are Mochi, Louis's personal AI assistant living at the top of their screen."));
        assert!(p.contains("web search access"));
        assert!(p.contains("light Markdown"));
        let p = system_prompt_for(None, false);
        assert!(p.starts_with("You are Mochi, a personal AI assistant living at the top of the user's screen."));
        assert!(!p.contains("web search"));
        assert!(p.contains("no web access"));
    }

    #[test]
    fn history_survives_a_restart_and_new_chat_still_remembers_it() {
        let dir = std::env::temp_dir().join(format!("coucou-chat-test-{}", std::process::id()));
        let file = dir.join("chat-history.json");
        let _ = std::fs::remove_dir_all(&dir);
        let chat = Chat { file: Some(file.clone()), ..Default::default() };
        let t = chat.begin("anthropic");
        chat.commit(&t, json!({"role":"user","content":"Oi"}), json!({"role":"assistant","content":"Olá"}), "Oi", "Olá");
        let reloaded = load_plain(&file);
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded[0], json!({"role":"user","content":"Oi"}));
        assert_eq!(reloaded[1], json!({"role":"assistant","content":"Olá"}));
        // New chat: the window starts empty, the model still gets what was said.
        chat.reset();
        assert_eq!(load_plain(&file).len(), 2);
        assert!(chat.plain_turns().is_empty());
        let t = chat.begin("anthropic");
        assert!(t.first);
        assert_eq!(t.history.len(), 2);
        // And after a restart too.
        let again = Chat { inner: Mutex::new(Conversation { plain: load_plain(&file), view_from: 2, ..Default::default() }), file: Some(file.clone()) };
        assert_eq!(again.begin("openai").history.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remember_lines_are_hidden_and_kept() {
        let (shown, notes) = split_memories("Ok, I'll act as a wrapper.\n[[remember: act as a wrapper]]");
        assert_eq!(shown, "Ok, I'll act as a wrapper.");
        assert_eq!(notes, vec!["act as a wrapper".to_string()]);
        let (shown, notes) = split_memories("No notes here.");
        assert_eq!(shown, "No notes here.");
        assert!(notes.is_empty());
        // While it streams, a half-written note is already hidden.
        assert_eq!(split_memories("Sure. [[remember: be br").0, "Sure.");
        let p = with_memory("base".into(), Some("- act as a wrapper".into()));
        assert!(p.contains("[[remember:") && p.ends_with("- act as a wrapper"));
    }

    #[test]
    fn a_damaged_history_file_is_ignored_whole() {
        let dir = std::env::temp_dir().join(format!("coucou-chat-bad-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("h.json");
        std::fs::write(&file, r#"[{"role":"assistant","content":"x"}]"#).unwrap();
        assert!(load_plain(&file).is_empty());
        std::fs::write(&file, "not json").unwrap();
        assert!(load_plain(&file).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn everything_is_saved_and_the_newest_whole_turns_are_sent() {
        let dir = std::env::temp_dir().join(format!("coucou-chat-cap-{}", std::process::id()));
        let file = dir.join("h.json");
        let mut plain = Vec::new();
        for i in 0..150 {
            plain.push(json!({"role":"user","content":format!("q{i} {}", "x".repeat(2000))}));
            plain.push(json!({"role":"assistant","content":format!("a{i}")}));
        }
        save_plain(&file, &plain);
        assert_eq!(load_plain(&file).len(), 300);
        let sent = within_budget(&plain);
        assert!(sent.len() < 300 && sent.len() % 2 == 0);
        assert_eq!(sent[0]["role"], "user");
        assert_eq!(sent[sent.len() - 1]["content"], "a149");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn standing_instructions_go_last_and_empty_ones_change_nothing() {
        assert_eq!(with_instructions("base".into(), None), "base");
        let p = with_instructions("base".into(), Some("Seja breve.".into()));
        assert!(p.starts_with("base"));
        assert!(p.ends_with("Seja breve."));
    }

    #[test]
    fn context_goes_with_the_first_question_only() {
        let file = ChatContext::File { name: "a.txt".into(), path: "/x/a.txt".into() };
        assert_eq!(plain_question(true, Some(&file), "why?"), "File: a.txt\n\nwhy?");
        assert_eq!(plain_question(false, Some(&file), "why?"), "why?");
        let win = ChatContext::Window { app_name: "Code".into(), title: "main.rs".into(), url: None };
        assert_eq!(plain_question(true, Some(&win), "q"), "Context — App: Code, Window: main.rs\n\nq");
        assert_eq!(window_line("Edge", "Docs", Some("https://x.dev")), "Context — App: Edge, Window: Docs, URL: https://x.dev");
    }

    #[test]
    fn the_model_comes_from_the_settings_or_the_provider_default() {
        let mut s = Settings::default();
        assert_eq!(model_for(&s, "anthropic"), claude::DEFAULT_MODEL);
        assert_eq!(model_for(&s, "openai"), openai_compat::provider("openai").unwrap().default_model);
        assert_eq!(model_for(&s, "ollama"), "");
        s.chat_models.insert("openai".into(), " gpt-x ".into());
        s.chat_models.insert("ollama".into(), "llama3.2".into());
        s.model = "claude-haiku-4-5".into();
        assert_eq!(model_for(&s, "openai"), "gpt-x");
        assert_eq!(model_for(&s, "ollama"), "llama3.2");
        assert_eq!(model_for(&s, "anthropic"), "claude-haiku-4-5");
    }

    #[test]
    fn only_files_in_the_inbox_ride_along() {
        let base = std::env::temp_dir().join(format!("coucou-chat-ctx-{}", std::process::id()));
        let inbox = base.join("inbox");
        std::fs::create_dir_all(inbox.join("sub")).unwrap();
        std::fs::write(inbox.join("a.txt"), b"a").unwrap();
        std::fs::write(base.join("secret.txt"), b"s").unwrap();
        std::fs::write(inbox.join("sub").join("b.txt"), b"b").unwrap();
        assert!(is_inside(&inbox, &inbox.join("a.txt")));
        assert!(!is_inside(&inbox, &base.join("secret.txt")));
        assert!(!is_inside(&inbox, &inbox.join("..").join("secret.txt")));
        assert!(!is_inside(&inbox, &inbox.join("sub").join("b.txt")));
        assert!(!is_inside(&inbox, &inbox.join("missing.txt")));
        assert!(!is_inside(&inbox, &inbox));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("secret.txt"), inbox.join("link.txt")).unwrap();
            assert!(!is_inside(&inbox, &inbox.join("link.txt")));
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
