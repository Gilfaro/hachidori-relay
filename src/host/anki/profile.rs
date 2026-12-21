// SPDX-License-Identifier: GPL-3.0-or-later
//! The language profile an Anki request is for (upstream docs/languages.md 5.4
//! and 12): once the records have profiles, a request names its profile, and
//! the Template ids it carries become keys of that profile's Templates
//! (`profileTemplateKey`), so the configuration cache and digests are the
//! profile's own. A plain id is the single-profile shape.

use serde_json::{Map, Value, json};

use crate::host::js;
use crate::host::settings::profiles;

/// `PROFILE_TEMPLATE_SEPARATOR`: Template ids hold no control characters, so a
/// key cannot be mistaken for one.
const SEPARATOR: char = '\u{0}';

/// `profileTemplateKey`: a Template of a profile, and the custom Anki button
/// whose marker substitutions it renders with (More custom buttons).
pub(super) fn template_key(profile_id: Option<&str>, template_id: Option<&Value>, button_id: Option<&str>) -> Value {
    let template = template_id.filter(|id| !id.is_null()).map_or_default(|id| js::to_string(Some(id)));
    let profile = profile_id.unwrap_or_default();
    let button = button_id.map_or_default(|id| format!("{SEPARATOR}{id}"));
    Value::from(format!("{SEPARATOR}{profile}{SEPARATOR}{template}{button}"))
}

/// What a Template key names (`profileTemplateTarget`).
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Target {
    pub(super) profile: Option<String>,
    pub(super) template: Option<Value>,
    pub(super) button: Option<String>,
}

/// `profileTemplateTarget`: the profile, Template and button a key names, or
/// none and the id itself.
pub(super) fn template_target(key: Option<&Value>) -> Target {
    let Some(text) = key.and_then(Value::as_str).filter(|text| text.starts_with(SEPARATOR)) else {
        return Target { template: key.cloned(), ..Target::default() };
    };
    let mut parts = text.split(SEPARATOR).skip(1);
    let profile = parts.next().filter(|id| !id.is_empty()).map(str::to_owned);
    let template = parts.next().filter(|id| !id.is_empty()).map(Value::from);
    let button = parts.next().map(str::to_owned);
    Target { profile, template, button }
}

/// `requestProfile`: its Template key's profile, or the one a request that
/// reads no Template names.
pub(super) fn request_profile(request: &Value) -> Option<String> {
    template_target(request.get("templateId")).profile.or_else(|| request.get("profileId").and_then(Value::as_str).map(str::to_owned))
}

/// `withAnkiProfile`: the message with its Template ids made keys of the
/// profile it names, and of the custom button a request names, and its request
/// carrying the profile.
pub(super) fn with_anki_profile(mut message: Value) -> Result<Value, String> {
    let names_button = |value: Option<&Value>| value.is_some_and(|value| value.get("buttonId").is_some());
    let buttons = names_button(Some(&message))
        || names_button(message.get("request"))
        || message.get("requests").and_then(Value::as_array).is_some_and(|requests| requests.iter().any(|r| names_button(Some(r))));
    let named = message.get("profileId");
    if named.is_none() && !buttons {
        return Ok(message);
    }
    let profile = match named {
        None => None,
        Some(named) => match named.as_str().filter(|id| !id.is_empty()) {
            Some(id) => Some(id.to_owned()),
            None => return Err("the Anki request named an invalid profile".to_owned()),
        },
    };
    // A custom Anki button with marker substitutions names itself beside its
    // Template (More custom buttons); its configuration is the Template's with
    // the button's substitutions, read from this host's settings.
    let key = |value: &Map<String, Value>| -> Result<Value, String> {
        let button = match value.get("buttonId") {
            None => None,
            Some(id) => match id.as_str().filter(|id| !id.is_empty()) {
                Some(id) => Some(id),
                None => return Err("the Anki request named an invalid button".to_owned()),
            },
        };
        Ok(if profile.is_none() && button.is_none() {
            value.get("templateId").cloned().unwrap_or(Value::Null)
        } else {
            template_key(profile.as_deref(), value.get("templateId"), button)
        })
    };
    let scoped = |request: &mut Value| -> Result<(), String> {
        if let Some(request) = request.as_object_mut() {
            let key = key(request)?;
            request.insert("templateId".to_owned(), key);
            if let Some(profile) = &profile {
                request.insert("profileId".to_owned(), Value::from(profile.as_str()));
            }
        }
        Ok(())
    };
    let kind = message.get("type").and_then(Value::as_str).unwrap_or_default().to_owned();
    let Some(fields) = message.as_object_mut() else { return Ok(message) };
    if fields.contains_key("templateId") || kind == "hd_anki_status" || kind == "hd_anki_screenshot" {
        let key = key(fields)?;
        fields.insert("templateId".to_owned(), key);
    }
    if let Some(request) = fields.get_mut("request") {
        scoped(request)?;
    } else if kind == "hd_anki_browse"
        && let Some(expression) = fields.get("expression").filter(|expression| expression.is_string()).cloned()
    {
        let mut request = json!({ "expression": expression });
        scoped(&mut request)?;
        fields.insert("request".to_owned(), request);
    }
    if let Some(Value::Array(requests)) = fields.get_mut("requests") {
        requests.iter_mut().try_for_each(scoped)?;
    }
    Ok(message)
}

/// `ankiLanguageFamilies`: none for a request that names no language or a
/// language whose pack lists note-type families (Japanese), else an empty list.
pub(super) fn language_families(language: Option<&str>) -> Option<Vec<Value>> {
    let language = language?;
    (!profiles::option_requirement_met(&Value::from("ankiNoteTypeFamilies"), Some(language), &Map::new())).then(Vec::new)
}

/// `ankiLanguageConfig`: a Template's configuration in a profile's language.
pub(super) fn language_config(mut config: Map<String, Value>, language: Option<&str>) -> Map<String, Value> {
    if let Some(families) = language_families(language) {
        config.insert("noteTypeFamilies".to_owned(), Value::Array(families));
    }
    config
}

/// `inLanguage`: with the language of `profile` (`{language, packSettings}`).
pub(super) fn in_language(config: Map<String, Value>, profile: Option<&Value>) -> Map<String, Value> {
    language_config(config, profile.and_then(|profile| profile["language"].as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_names_its_templates_by_key() {
        assert_eq!(template_key(Some("en"), Some(&json!("t")), None), json!("\u{0}en\u{0}t"));
        assert_eq!(template_key(Some("en"), None, None), json!("\u{0}en\u{0}"));
        assert_eq!(template_key(None, Some(&json!("t")), Some("b")), json!("\u{0}\u{0}t\u{0}b"));
        let target = |profile: Option<&str>, template: Option<Value>, button: Option<&str>| Target {
            profile: profile.map(str::to_owned),
            template,
            button: button.map(str::to_owned),
        };
        assert_eq!(template_target(Some(&json!("\u{0}en\u{0}t"))), target(Some("en"), Some(json!("t")), None));
        assert_eq!(template_target(Some(&json!("\u{0}en\u{0}"))), target(Some("en"), None, None));
        assert_eq!(template_target(Some(&json!("\u{0}\u{0}t\u{0}b"))), target(None, Some(json!("t")), Some("b")));
        assert_eq!(template_target(Some(&json!("t"))), target(None, Some(json!("t")), None));
        assert_eq!(template_target(None), target(None, None, None));
        assert_eq!(request_profile(&json!({ "templateId": "\u{0}ar\u{0}t", "profileId": "en" })), Some("ar".to_owned()));
        assert_eq!(request_profile(&json!({ "profileId": "en" })), Some("en".to_owned()));
    }

    #[test]
    fn with_anki_profile_scopes_the_template_ids_and_requests() {
        let status = with_anki_profile(json!({ "type": "hd_anki_status", "profileId": "en" })).unwrap();
        assert_eq!(status["templateId"], "\u{0}en\u{0}");
        let view = with_anki_profile(json!({ "type": "hd_anki_view", "profileId": "en", "request": { "templateId": "t" } })).unwrap();
        assert_eq!(view["request"], json!({ "templateId": "\u{0}en\u{0}t", "profileId": "en" }));
        assert!(view.get("templateId").is_none());
        let browse = with_anki_profile(json!({ "type": "hd_anki_browse", "profileId": "en", "expression": "cat" })).unwrap();
        assert_eq!(browse["request"], json!({ "expression": "cat", "templateId": "\u{0}en\u{0}", "profileId": "en" }));
        let plain = json!({ "type": "hd_anki_status", "templateId": "t" });
        assert_eq!(with_anki_profile(plain.clone()).unwrap(), plain);
        assert!(with_anki_profile(json!({ "type": "hd_anki_status", "profileId": "" })).is_err());
        // A custom button's request is keyed by its button, with or without a profile.
        let button = with_anki_profile(json!({ "type": "hd_anki_view", "request": { "templateId": "t", "buttonId": "b" } })).unwrap();
        assert_eq!(button["request"], json!({ "templateId": "\u{0}\u{0}t\u{0}b", "buttonId": "b" }));
        let both = with_anki_profile(json!({ "type": "hd_anki_status", "profileId": "en", "buttonId": "b", "templateId": "t" })).unwrap();
        assert_eq!(both["templateId"], "\u{0}en\u{0}t\u{0}b");
        assert!(with_anki_profile(json!({ "type": "hd_anki_status", "buttonId": "" })).is_err());
    }

    #[test]
    fn only_a_language_without_families_names_none() {
        assert_eq!(language_families(None), None);
        assert_eq!(language_families(Some("ja")), None);
        assert_eq!(language_families(Some("en")), Some(Vec::new()));
        let config = Map::from_iter([("model".to_owned(), json!("Basic"))]);
        assert_eq!(language_config(config.clone(), Some("ja")), config);
        assert_eq!(language_config(config, Some("en"))["noteTypeFamilies"], json!([]));
    }
}
