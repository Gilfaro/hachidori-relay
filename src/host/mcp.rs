// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration for native MCP clients over the sharing relay (upstream
//! extension/mcp-host.js, docs/mcp.md): `hd_mcp_describe` describes the
//! settings of a profile with their metadata, and `hd_mcp_options_write`,
//! `hd_mcp_select_profile` and `hd_mcp_user_script_write` change them through
//! the ordinary writers. Credentials never leave in a reply (`redactSecrets`).
//!
//! The settings' metadata the extension keeps beside them (its version, choices,
//! ranges, requirements, experimental features and themes) is recorded from it
//! by scripts/mcp-metadata.mjs into mcp.json.

use std::sync::OnceLock;

use serde_json::{Map, Value, json};

use super::local::failure_with_code;
use super::registry;
use super::settings::profile_worker::{self, Coded};
use super::settings::worker::{self, Sender, Storage, object};
use super::settings::{options, profiles};
use super::store;

/// `MCP_TARGET`.
pub(crate) const TARGET: &str = "hachidori-mcp";
/// `MCP_CAPABILITY`.
pub(crate) const CAPABILITY: &str = "mcp-configuration-v1";
/// `FORWARDED_REQUESTS[MCP_TARGET]`.
pub(crate) const REQUESTS: [&str; 4] = ["hd_mcp_describe", "hd_mcp_options_write", "hd_mcp_select_profile", "hd_mcp_user_script_write"];
/// `debug-log.js`' `REDACTED`.
const REDACTED: &str = "[redacted]";

type Result<T> = std::result::Result<T, Coded>;

/// What scripts/mcp-metadata.mjs recorded from the extension.
fn metadata() -> &'static Value {
    static METADATA: OnceLock<Value> = OnceLock::new();
    METADATA.get_or_init(|| serde_json::from_str(include_str!("mcp.json")).unwrap_or_default())
}

fn mcp_object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

/// `mergeMcpPatch`: nested settings patches keep their siblings (credentials
/// above all); arrays replace as a unit, as in Settings.
pub(crate) fn merge_patch(current: Option<&Value>, patch: &Value) -> Value {
    let Some(patch) = patch.as_object() else { return patch.clone() };
    let mut merged = mcp_object(current).cloned().unwrap_or_default();
    for (key, value) in patch {
        let next = merge_patch(merged.get(key), value);
        merged.insert(key.clone(), next);
    }
    Value::Object(merged)
}

/// `syncAnkiTemplate`: Anki's flat fields mirror its first Template for older
/// readers. A supplied Templates array replaces that projection; a flat patch
/// edits the first one.
fn sync_anki_template(anki: &mut Map<String, Value>, source: &Map<String, Value>) {
    if source.contains_key("templates") {
        let Some(first) = anki.get("templates").and_then(|templates| templates.get(0)).and_then(Value::as_object).cloned() else { return };
        for key in options::ANKI_TEMPLATE_CONFIG_KEYS {
            match first.get(key) {
                Some(value) => anki.insert(key.to_owned(), value.clone()),
                None => anki.remove(key),
            };
        }
        return;
    }
    let flat: Vec<(String, Value)> = options::ANKI_TEMPLATE_CONFIG_KEYS
        .iter()
        .filter(|key| source.contains_key(**key))
        .map(|key| ((*key).to_owned(), anki.get(*key).cloned().unwrap_or(Value::Null)))
        .collect();
    let Some(first) = anki.get_mut("templates").and_then(|templates| templates.get_mut(0)).and_then(Value::as_object_mut) else {
        return;
    };
    for (key, value) in flat {
        first.insert(key, value);
    }
}

/// `optionsPatch`.
fn options_patch(options: &Map<String, Value>, source: Option<&Value>) -> Result<Map<String, Value>> {
    let source = mcp_object(source).ok_or("Supply a settings patch object.")?;
    if let Some(key) = source.keys().find(|key| !options::defaults().contains_key(*key)) {
        return Err(format!("Unknown setting: {key}").into());
    }
    // Merge only supplied keys; the ordinary writer validates values and
    // refuses a stale baseRevision.
    let mut patch: Map<String, Value> = source.iter().map(|(key, value)| (key.clone(), merge_patch(options.get(key), value))).collect();
    if let (Some(Value::Object(anki)), Some(Value::Object(supplied))) = (patch.get_mut("anki"), source.get("anki")) {
        sync_anki_template(anki, supplied);
    }
    Ok(patch)
}

/// `scriptsPatch`.
fn scripts_patch(scripts: Option<&Value>, message: &Value) -> Result<Vec<Value>> {
    let mut scripts = scripts.and_then(Value::as_array).cloned().unwrap_or_default();
    let id = message.get("id");
    let index = scripts.iter().position(|script| script.get("id") == id);
    let Some(id) = id.and_then(Value::as_str).filter(|id| !id.is_empty()) else {
        return Err("Supply a stable userscript id.".into());
    };
    if message.get("remove") == Some(&Value::Bool(true)) {
        let index = index.ok_or("The userscript no longer exists.")?;
        scripts.remove(index);
        return Ok(scripts);
    }
    let Some(fields) = mcp_object(message.get("script"))
        .filter(|fields| fields.keys().all(|key| ["name", "enabled", "javascript", "css"].contains(&key.as_str())))
    else {
        return Err("Supply userscript name, enabled, javascript and/or css fields.".into());
    };
    let previous = index.map_or_else(
        || object(json!({ "id": id, "name": "", "enabled": true, "javascript": "", "css": "" })),
        |index| scripts[index].as_object().cloned().unwrap_or_default(),
    );
    let mut script = previous.clone();
    script.extend(fields.clone());
    if ["name", "javascript", "css"].iter().any(|key| fields.contains_key(*key) && script.get(*key) != previous.get(*key)) {
        script.remove("store");
    }
    match index {
        None => scripts.push(Value::Object(script)),
        Some(index) => scripts[index] = Value::Object(script),
    }
    Ok(scripts)
}

/// The extension's `scriptStatus` where `chrome.userScripts` is unavailable:
/// this host runs no pages, and each linked browser registers the userscripts
/// it receives.
fn script_status() -> Value {
    json!({
        "available": false,
        "registered": false,
        "reloadRequired": true,
        "instruction": "This host is the Hachidori relay, which runs no pages: each linked browser runs the userscripts it \
            receives once Allow User Scripts is on there. Reload the page after saving JavaScript.",
    })
}

/// The languages `hd_mcp_describe` lists, from the packs this host ships.
fn languages() -> Vec<Value> {
    registry::codes()
        .filter_map(registry::get)
        .map(|pack| {
            let host = pack.get("host");
            let mut language = object(json!({
                "code": pack["code"],
                "name": pack["name"],
                "nativeName": pack["nativeName"],
                "settings": pack["settings"],
                "recommendedDictionaries": host.and_then(|host| host.get("recommendedDictionaries")).cloned().unwrap_or(json!([])),
            }));
            if let Some(tts) = host.and_then(|host| host.get("ttsLanguage")) {
                language.insert("ttsLanguage".to_owned(), tts.clone());
            }
            Value::Object(language)
        })
        .collect()
}

/// `createMcpHost`'s handler: one MCP request, answered as `workerReply`.
pub(crate) fn handle(storage: &impl Storage, message: &Value) -> Value {
    match answer(storage, message) {
        Ok(result) => worker::reply(message, result),
        Err(Coded { error, code }) => failure_with_code(message, &error, code),
    }
}

fn answer(storage: &impl Storage, message: &Value) -> Result<Map<String, Value>> {
    let stored_options = storage.read(worker::OPTIONS_KEY);
    let selection = storage.read(profiles::LANGUAGE_SELECTION_KEY);
    let active = profiles::active_profile_id(stored_options.as_ref(), selection.as_ref());
    let profile_id = match message.get("profileId") {
        None | Some(Value::Null) => active.clone(),
        Some(id) => id.as_str().unwrap_or_default().to_owned(),
    };
    let list = profiles::profiles(stored_options.as_ref());
    if message.get("profileId").is_some_and(|id| !id.is_null() && !id.is_string())
        || !list.iter().any(|profile| profile["id"] == profile_id.as_str())
    {
        return Err("The selected language profile no longer exists.".into());
    }
    let options = profiles::project_options(stored_options.as_ref(), &profile_id, false);
    match message.get("type").and_then(Value::as_str).unwrap_or_default() {
        "hd_mcp_describe" => {
            let meta = metadata();
            let state = storage.read(store::DICTIONARY_STATE);
            let dictionaries = profiles::project_dictionary_state(state.as_ref(), &profile_id)
                .and_then(|state| state.get("dictionaries").cloned())
                .unwrap_or(json!([]));
            let described = json!({
                "version": meta["version"],
                "profileId": profile_id,
                "revision": stored_options.as_ref().and_then(|options| options.get("revision")).cloned().unwrap_or(json!(0)),
                "activeProfileId": active,
                "selection": profiles::normalise_language_selection(selection.as_ref()),
                "profiles": list.iter().map(|profile| {
                    json!({ "id": profile["id"], "language": profile["language"], "packSettings": profile["packSettings"] })
                }).collect::<Vec<_>>(),
                "options": options,
                "effectiveOptions": profiles::project_options(stored_options.as_ref(), &profile_id, true),
                "defaults": options::defaults(),
                "globalOptionKeys": profiles::GLOBAL_OPTION_KEYS.as_slice(),
                "choices": meta["choices"],
                "numberRanges": meta["numberRanges"],
                "optionRequirements": meta["optionRequirements"],
                "experimentalFeatures": meta["experimentalFeatures"],
                "languages": languages(),
                "dictionaries": dictionaries,
                "themes": meta["themes"],
                "userScriptRuntime": script_status(),
            });
            Ok(object(redact(&described)))
        }
        "hd_mcp_options_write" => {
            let patch = options_patch(&options, message.get("options"))?;
            Ok(write_options(storage, message, &profile_id, patch))
        }
        "hd_mcp_select_profile" => {
            if !profiles::languages_enabled(stored_options.as_ref()) {
                return Err("Enable Multiple languages before selecting a lookup language.".into());
            }
            let mut write = message.as_object().cloned().unwrap_or_default();
            write.insert("type".to_owned(), json!("hd_language_selection_write"));
            write.insert("activeProfileId".to_owned(), json!(profile_id));
            profile_worker::language_selection_write(storage, &Value::Object(write))
        }
        "hd_mcp_user_script_write" => {
            let scripts = scripts_patch(options.get("userScripts"), message)?;
            Ok(write_options(storage, message, &profile_id, object(json!({ "userScripts": scripts }))))
        }
        _ => Err("Unsupported MCP configuration request.".into()),
    }
}

/// `writeOptions`: the ordinary `hd_options_write` of `patch` for the profile,
/// its result redacted.
fn write_options(storage: &impl Storage, message: &Value, profile_id: &str, patch: Map<String, Value>) -> Map<String, Value> {
    let mut write = message.as_object().cloned().unwrap_or_default();
    write.insert("type".to_owned(), json!("hd_options_write"));
    write.insert("profileId".to_owned(), json!(profile_id));
    write.insert("options".to_owned(), Value::Object(patch));
    // Written as this host's own Settings would: nothing to make compatible.
    let mut reply =
        object(worker::handle_from(storage, &Value::Object(write), &[worker::LINKED_BUTTONS_CAPABILITY.to_owned()], Sender::Linked));
    reply.remove("type");
    reply.remove("requestId");
    if reply.get("error").is_some_and(Value::is_null) {
        reply.remove("error");
    }
    object(redact(&Value::Object(reply)))
}

/// `SECRET_KEY` (`/api.?key|token|secret|password/iu`): where in `text` a
/// credential's name starts and ends, at or after `from`.
fn secret_key_at(chars: &[char], at: usize) -> Option<usize> {
    let lower = |index: usize| chars.get(index).map(|c| c.to_lowercase().collect::<String>());
    let word =
        |index: usize, word: &str| word.chars().enumerate().all(|(offset, c)| lower(index + offset).as_deref() == Some(&c.to_string()));
    for name in ["token", "secret", "password"] {
        if word(at, name) {
            return Some(at + name.chars().count());
        }
    }
    if word(at, "api") {
        if word(at + 3, "key") {
            return Some(at + 6);
        }
        // `.` matches any one character but a line terminator.
        if chars.get(at + 3).is_some_and(|c| !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')) && word(at + 4, "key") {
            return Some(at + 7);
        }
    }
    None
}

fn secret_key(name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    (0..chars.len()).any(|at| secret_key_at(&chars, at).is_some())
}

/// `\w` and `-`.
fn word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// `\s`.
fn space(c: char) -> bool {
    crate::host::js::is_space(c)
}

/// `AUTHORIZATION` (`/\b(Bearer|Basic)\s+[\w.~+/=-]+/gu`) replaced by its
/// scheme and `[redacted]`.
fn redact_authorization(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let boundary = at == 0 || !(chars[at - 1].is_ascii_alphanumeric() || chars[at - 1] == '_');
        let scheme = ["Bearer", "Basic"]
            .into_iter()
            .find(|scheme| boundary && scheme.chars().enumerate().all(|(offset, c)| chars.get(at + offset) == Some(&c)));
        if let Some(scheme) = scheme {
            let mut end = at + scheme.len();
            let spaces = chars[end..].iter().take_while(|c| space(**c)).count();
            end += spaces;
            let token = chars[end..].iter().take_while(|c| c.is_ascii_alphanumeric() || "_.~+/=-".contains(**c)).count();
            if spaces > 0 && token > 0 {
                out.push_str(scheme);
                out.push(' ');
                out.push_str(REDACTED);
                at = end + token;
                continue;
            }
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// One `SECRET_FIELD` match at `at`: where the name and separator end, and
/// where the value ends.
fn secret_field_at(chars: &[char], at: usize) -> Option<(usize, usize)> {
    if at > 0 && word_char(chars[at - 1]) {
        return None;
    }
    let quoted = usize::from(chars.get(at).is_some_and(|c| *c == '"' || *c == '\''));
    let name_start = at + quoted;
    let run = chars[name_start..].iter().take_while(|c| word_char(**c)).count();
    // `[\w-]*` before the name, longest first, as the pattern backtracks.
    for prefix in (0..=run).rev() {
        let Some(key_end) = secret_key_at(chars, name_start + prefix) else { continue };
        let mut end = key_end + chars[key_end..].iter().take_while(|c| word_char(**c)).count();
        if chars.get(end).is_some_and(|c| *c == '"' || *c == '\'') {
            end += 1;
        }
        end += chars[end..].iter().take_while(|c| space(**c)).count();
        if !chars.get(end).is_some_and(|c| *c == ':' || *c == '=') {
            continue;
        }
        end += 1;
        end += chars[end..].iter().take_while(|c| space(**c)).count();
        let value_end = match chars.get(end) {
            Some(quote @ ('"' | '\'')) => chars[end + 1..].iter().position(|c| c == quote).map(|close| end + 1 + close + 1),
            Some(_) => {
                let length = chars[end..].iter().take_while(|c| !space(**c) && !"\"',;&}".contains(**c)).count();
                (length > 0).then_some(end + length)
            }
            None => None,
        };
        if let Some(value_end) = value_end {
            return Some((end, value_end));
        }
    }
    None
}

/// `SECRET_FIELD` replaced by `redactSecretField`: a credential assignment
/// keeps its name, and a quoted value stays quoted.
fn redact_secret_fields(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        if let Some((value_start, value_end)) = secret_field_at(&chars, at) {
            out.extend(&chars[at..value_start]);
            if chars[value_start] == '"' || chars[value_start] == '\'' {
                out.push('"');
                out.push_str(REDACTED);
                out.push('"');
            } else {
                out.push_str(REDACTED);
            }
            at = value_end;
            continue;
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// `redactSecrets`: credentials in structured values and embedded assignments,
/// including custom JavaScript and CSS, replaced without truncating code or
/// redacting its labels. An empty value stays empty.
pub(crate) fn redact(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::from(redact_secret_fields(&redact_authorization(text))),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, entry)| {
                    let hidden = secret_key(key) && entry.as_str().is_some_and(|text| !text.is_empty());
                    (key.clone(), if hidden { Value::from(REDACTED) } else { redact(entry) })
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[derive(Default)]
    struct Memory(RefCell<Map<String, Value>>);

    impl Storage for Memory {
        fn read(&self, key: &str) -> Option<Value> {
            self.0.borrow().get(key).cloned()
        }

        fn write(&self, values: Map<String, Value>) -> std::result::Result<(), String> {
            let mut stored = self.0.borrow_mut();
            for (key, value) in values {
                if value.is_null() {
                    stored.remove(&key);
                } else {
                    stored.insert(key, value);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn secrets_are_redacted_as_the_debug_log_redacts_them() {
        let value = json!({
            "anki": { "apiKey": "k", "url": "http://127.0.0.1:8765" },
            "token": "",
            "userScripts": [{ "javascript": "const apiKey = 'abc'; fetch(u, {headers: {Authorization: \"Bearer x.y\"}}); my_token=zz;" }],
        });
        let redacted = redact(&value);
        assert_eq!(redacted["anki"]["apiKey"], REDACTED);
        assert_eq!(redacted["token"], "");
        assert_eq!(redacted["anki"]["url"], "http://127.0.0.1:8765");
        assert_eq!(
            redacted["userScripts"][0]["javascript"],
            "const apiKey = \"[redacted]\"; fetch(u, {headers: {Authorization: \"Bearer [redacted]\"}}); my_token=[redacted];"
        );
        assert_eq!(redact(&json!("api.key: 5, password=\"x\"")), json!("api.key: [redacted], password=\"[redacted]\""));
        assert_eq!(redact(&json!("tokens are fine")), json!("tokens are fine"));
    }

    #[test]
    fn patches_merge_objects_and_replace_arrays() {
        let current = json!({ "url": "u", "apiKey": "k", "templates": [{ "id": "a" }, { "id": "b" }] });
        let merged = merge_patch(Some(&current), &json!({ "url": "v", "templates": [{ "id": "c" }] }));
        assert_eq!(merged, json!({ "url": "v", "apiKey": "k", "templates": [{ "id": "c" }] }));
    }

    #[test]
    fn a_flat_anki_patch_edits_the_first_template() {
        let mut anki = object(json!({ "deck": "New", "templates": [{ "id": "t", "deck": "Old" }] }));
        sync_anki_template(&mut anki, &object(json!({ "deck": "New" })));
        assert_eq!(anki["templates"][0]["deck"], "New");
    }

    #[test]
    fn describe_names_the_profile_and_hides_credentials() {
        let storage = Memory::default();
        storage.write(object(json!({ "options": { "anki": { "apiKey": "secret-key" } } }))).unwrap();
        let reply = handle(&storage, &json!({ "target": TARGET, "type": "hd_mcp_describe", "requestId": 1 }));
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["profileId"], "ja");
        assert_eq!(reply["options"]["anki"]["apiKey"], REDACTED);
        assert!(reply["languages"].as_array().is_some_and(|languages| languages.iter().any(|language| language["code"] == "en")));
        assert!(reply["themes"]["themes"].is_array());
        let missing = handle(&storage, &json!({ "type": "hd_mcp_describe", "profileId": "en" }));
        assert_eq!(missing["error"], "The selected language profile no longer exists.");
    }

    #[test]
    fn options_writes_refuse_unknown_settings_and_write_known_ones() {
        let storage = Memory::default();
        let unknown = handle(&storage, &json!({ "type": "hd_mcp_options_write", "baseRevision": 0, "options": { "bogus": 1 } }));
        assert_eq!(unknown["error"], "Unknown setting: bogus");
        let written = handle(&storage, &json!({ "type": "hd_mcp_options_write", "baseRevision": 0, "options": { "maxResults": 9 } }));
        assert_eq!(written["ok"], true, "{written}");
        assert_eq!(storage.read("options").unwrap()["maxResults"], 9);
    }

    #[test]
    fn userscripts_are_added_edited_and_removed_by_id() {
        let storage = Memory::default();
        let add =
            json!({ "type": "hd_mcp_user_script_write", "baseRevision": 0, "id": "s1", "script": { "name": "One", "javascript": "x" } });
        assert_eq!(handle(&storage, &add)["ok"], true);
        let scripts = &storage.read("options").unwrap()["userScripts"];
        assert_eq!(scripts[0]["id"], "s1");
        assert_eq!(scripts[0]["enabled"], true);
        let revision = storage.read("options").unwrap()["revision"].clone();
        let remove = json!({ "type": "hd_mcp_user_script_write", "baseRevision": revision, "id": "s1", "remove": true });
        assert_eq!(handle(&storage, &remove)["ok"], true);
        assert_eq!(storage.read("options").unwrap()["userScripts"], json!([]));
        let bad = handle(&storage, &json!({ "type": "hd_mcp_user_script_write", "id": "s2", "script": { "other": 1 } }));
        assert_eq!(bad["error"], "Supply userscript name, enabled, javascript and/or css fields.");
    }

    #[test]
    fn selecting_a_profile_needs_multiple_languages() {
        let storage = Memory::default();
        let refused = handle(&storage, &json!({ "type": "hd_mcp_select_profile", "baseRevision": 0 }));
        assert_eq!(refused["error"], "Enable Multiple languages before selecting a lookup language.");
    }

    #[test]
    fn the_recorded_metadata_matches_this_host() {
        let meta = metadata();
        assert_eq!(meta["defaults"], Value::Object(options::defaults().clone()));
        assert_eq!(meta["globalOptionKeys"], json!(profiles::GLOBAL_OPTION_KEYS.as_slice()));
        let features: Vec<&str> = meta["experimentalFeatures"].as_array().unwrap().iter().filter_map(|f| f["id"].as_str()).collect();
        assert_eq!(features, options::EXPERIMENTAL_FEATURES);
    }
}
