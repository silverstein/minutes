use minutes_core::{config::VoiceLiveConfig, Config};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};

pub(crate) fn available() -> bool {
    cfg!(all(feature = "voice-live", target_os = "macos"))
}

pub(crate) fn desktop_voice_name(configured: &str) -> &str {
    if configured.trim().is_empty() {
        "Aoede"
    } else {
        configured.trim()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VoiceSettings {
    available: bool,
    enabled: bool,
    needs_consent: bool,
    provider: String,
    voice_name: String,
    model: String,
    thinking_level: String,
    persona: String,
    brain_search: bool,
    knowledge_path: String,
    screen_on_request: bool,
    ask_agent: bool,
    html_prototypes: bool,
    desktop_control: bool,
    clipboard: bool,
    music: bool,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VoicePreferencesPatch {
    model: Option<String>,
    thinking_level: Option<String>,
    persona: Option<String>,
    brain_search: Option<bool>,
    screen_on_request: Option<bool>,
    ask_agent: Option<bool>,
    html_prototypes: Option<bool>,
    desktop_control: Option<bool>,
    clipboard: Option<bool>,
    music: Option<bool>,
}

fn settings(config: &Config) -> VoiceSettings {
    let voice = &config.voice_live;
    let knowledge_path = config.knowledge.path.to_string_lossy().trim().to_string();
    VoiceSettings {
        available: available(),
        enabled: voice.enabled && voice.allow_cloud,
        needs_consent: !voice.allow_cloud,
        provider: if voice.provider == "gemini" {
            "Google".into()
        } else {
            voice.provider.clone()
        },
        voice_name: desktop_voice_name(&voice.voice_name).into(),
        model: voice.model.clone(),
        thinking_level: voice.thinking_level.clone(),
        persona: voice.persona.clone(),
        brain_search: voice.brain_search,
        knowledge_path,
        screen_on_request: voice.screen_on_request,
        ask_agent: voice.ask_agent,
        html_prototypes: voice.html_prototypes,
        desktop_control: voice.desktop_control,
        clipboard: voice.clipboard,
        music: voice.music,
    }
}

#[tauri::command]
pub(crate) fn cmd_voice_settings() -> VoiceSettings {
    settings(&Config::load())
}

fn update_enabled(
    config: &mut VoiceLiveConfig,
    enabled: bool,
    consent: bool,
) -> Result<(), String> {
    if enabled && config.provider != "gemini" {
        return Err("Choose Gemini as the Voice provider in your Minutes config.".into());
    }
    if enabled && !config.allow_cloud && !consent {
        return Err("Review and accept Voice privacy before enabling Voice.".into());
    }
    config.enabled = enabled;
    if enabled && consent {
        config.allow_cloud = true;
    }
    Ok(())
}

fn apply_preferences_patch(
    voice: &mut VoiceLiveConfig,
    patch: VoicePreferencesPatch,
) -> Result<(), String> {
    let next_model = patch
        .model
        .as_deref()
        .map(str::trim)
        .unwrap_or(voice.model.as_str());
    let next_thinking = patch
        .thinking_level
        .as_deref()
        .map(str::trim)
        .unwrap_or(voice.thinking_level.as_str());
    if patch.model.is_some() || patch.thinking_level.is_some() {
        minutes_core::interaction::live::LiveProfile::gemini_with_thinking(
            next_model,
            next_thinking,
        )?;
        voice.model = next_model.to_string();
        voice.thinking_level = next_thinking.to_ascii_lowercase();
    }
    if let Some(persona) = patch.persona {
        let normalized = persona.trim().to_ascii_lowercase();
        if !matches!(normalized.as_str(), "" | "morris") {
            return Err("Unsupported Voice persona.".into());
        }
        voice.persona = normalized;
    }
    if let Some(v) = patch.brain_search {
        voice.brain_search = v;
    }
    if let Some(v) = patch.screen_on_request {
        voice.screen_on_request = v;
    }
    if let Some(v) = patch.ask_agent {
        voice.ask_agent = v;
    }
    if let Some(v) = patch.html_prototypes {
        voice.html_prototypes = v;
    }
    if let Some(v) = patch.desktop_control {
        voice.desktop_control = v;
    }
    if let Some(v) = patch.clipboard {
        voice.clipboard = v;
    }
    if let Some(v) = patch.music {
        voice.music = v;
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn cmd_update_voice_preferences(
    patch: VoicePreferencesPatch,
) -> Result<VoiceSettings, String> {
    if !available() {
        return Err("Desktop Voice is unavailable in this build.".into());
    }
    let mut config = Config::load();
    apply_preferences_patch(&mut config.voice_live, patch)?;
    config.save().map_err(|error| error.to_string())?;
    Ok(settings(&config))
}

#[tauri::command]
pub(crate) fn cmd_set_voice_enabled(
    app: tauri::AppHandle,
    enabled: bool,
    consent: bool,
) -> Result<VoiceSettings, String> {
    if !available() {
        return Err("Desktop Voice is unavailable in this build.".into());
    }
    let mut config = Config::load();
    update_enabled(&mut config.voice_live, enabled, consent)?;
    config.save().map_err(|error| error.to_string())?;
    if !enabled {
        let state = app.state::<crate::commands::AppState>();
        crate::commands::cmd_stop_voice(app.clone(), state)?;
    }
    Ok(settings(&config))
}

#[tauri::command]
pub(crate) fn cmd_set_voice_name(voice_name: String) -> Result<(), String> {
    if !available() {
        return Err("Desktop Voice is unavailable in this build.".into());
    }
    if voice_name.len() > 64
        || !voice_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    {
        return Err("Choose a voice from the menu.".into());
    }
    let mut config = Config::load();
    config.voice_live.voice_name = voice_name;
    config.save().map_err(|error| error.to_string())
}

pub(crate) fn toggle(app: &tauri::AppHandle) -> Result<(), String> {
    if !available() {
        return Err("Desktop Voice is unavailable in this build.".into());
    }
    let state = app.state::<crate::commands::AppState>();
    if state
        .voice_active
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return crate::commands::cmd_stop_voice(app.clone(), state).map(|_| ());
    }
    let config = Config::load();
    if !config.voice_live.enabled || !config.voice_live.allow_cloud {
        crate::show_main_window(app);
        return app
            .emit_to("main", "voice:open-settings", ())
            .map_err(|e| e.to_string());
    }
    crate::commands::cmd_start_voice(app.clone(), state).map(|_| ())
}

#[tauri::command]
pub(crate) fn cmd_toggle_desktop_voice(app: tauri::AppHandle) -> Result<(), String> {
    toggle(&app)
}

#[tauri::command]
pub(crate) async fn cmd_test_voice() -> Result<String, String> {
    if !available() {
        return Err("Desktop Voice is unavailable in this build.".into());
    }
    #[cfg(feature = "voice-live")]
    {
        tauri::async_runtime::spawn_blocking(preview)
            .await
            .map_err(|_| "The voice test could not run.".to_string())?
    }
    #[cfg(not(feature = "voice-live"))]
    Err("Desktop Voice is unavailable in this build.".into())
}

#[cfg(feature = "voice-live")]
fn preview() -> Result<String, String> {
    use base64::Engine as _;
    use minutes_core::voice_live::protocol::{
        LiveClient, ServerEvent, SessionSetup, OUTPUT_SAMPLE_RATE,
    };
    use std::time::{Duration, Instant};

    let config = Config::load();
    let voice = &config.voice_live;
    if !voice.enabled || !voice.allow_cloud || voice.provider != "gemini" {
        return Err("Enable Voice before testing it.".into());
    }
    crate::secret_store::hydrate_voice_api_key_env(&crate::secret_store::voice_api_key_env(
        &config,
    )?);
    let key = minutes_core::voice_live::api_key(&config).map_err(|error| error.to_string())?;
    let redact = |raw: &str| {
        if key.is_empty() {
            raw.trim().to_string()
        } else {
            raw.replace(&key, "[redacted]").trim().to_string()
        }
    };
    let client = LiveClient::connect(&SessionSetup {
        model: voice.model.clone(),
        api_key: key.clone(),
        thinking_level: voice.thinking_level.clone(),
        system_instruction:
            "You are demonstrating a voice. Speak only the supplied sample sentence.".into(),
        function_declarations: Vec::new(),
        language: voice.language.clone(),
        voice_name: desktop_voice_name(&voice.voice_name).into(),
        manual_activity: true,
        proactive_audio: voice.proactive_audio,
        start_sensitivity: String::new(),
        end_sensitivity: String::new(),
        resume_handle: None,
    })
    .map_err(|err| {
        let detail = redact(&err.to_string());
        let _ = minutes_core::logging::append_log(&serde_json::json!({
            "ts": chrono::Local::now().to_rfc3339(),
            "level": "warn",
            "step": "voice_live_test_connect_failed",
            "file": "",
            "message": detail,
            "extra": { "model": voice.model, "thinking_level": voice.thinking_level },
        }));
        if detail.is_empty() {
            "Could not connect to Google. Check the Gemini key and your network.".to_string()
        } else {
            format!(
                "Could not connect to Google ({detail}). Check the Gemini key and your network."
            )
        }
    })?;
    let result = (|| {
        let deadline = Instant::now() + Duration::from_secs(20);
        let capacity = OUTPUT_SAMPLE_RATE as usize * 2 * 8;
        let mut audio = Vec::new();
        let mut requested = false;
        while let Ok(event) = client.inbox.recv_deadline(deadline) {
            match event {
                ServerEvent::SetupComplete if !requested => {
                    client
                        .send_text_turn("Say: Hello, I'm the voice you selected for Minutes.")
                        .map_err(|_| "Could not request the voice sample.".to_string())?;
                    requested = true;
                }
                ServerEvent::Audio(bytes) if requested => {
                    audio.extend(bytes.into_iter().take(capacity - audio.len()));
                    if audio.len() == capacity {
                        break;
                    }
                }
                ServerEvent::TurnComplete if !audio.is_empty() => break,
                ServerEvent::Error(reason) | ServerEvent::Closed(reason) => {
                    let detail = redact(&reason);
                    let _ = minutes_core::logging::append_log(&serde_json::json!({
                        "ts": chrono::Local::now().to_rfc3339(),
                        "level": "warn",
                        "step": "voice_live_test_closed",
                        "file": "",
                        "message": detail,
                        "extra": {
                            "model": voice.model,
                            "thinking_level": voice.thinking_level,
                            "requested_sample": requested,
                        },
                    }));
                    return Err(if detail.is_empty() {
                        "Google closed the voice test. Check the Gemini key and try again.".into()
                    } else {
                        format!(
                            "Google closed the voice test ({detail}). Check the Gemini key and model access, then try again."
                        )
                    });
                }
                _ => {}
            }
        }
        audio.truncate(audio.len() & !1);
        if audio.is_empty() {
            return Err("Google did not return a voice sample.".into());
        }
        Ok(base64::engine::general_purpose::STANDARD.encode(audio))
    })();
    client.close();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_voice_enable_requires_first_consent_and_keeps_it_after_turning_off() {
        let mut voice = VoiceLiveConfig::default();
        assert!(update_enabled(&mut voice, true, false).is_err());
        assert!(!voice.enabled && !voice.allow_cloud);
        update_enabled(&mut voice, false, true).unwrap();
        assert!(!voice.allow_cloud);
        update_enabled(&mut voice, true, true).unwrap();
        update_enabled(&mut voice, false, false).unwrap();
        assert!(!voice.enabled && voice.allow_cloud);
        update_enabled(&mut voice, true, false).unwrap();
        assert!(voice.enabled);
    }

    #[test]
    fn voice_preferences_patch_validates_models_persona_and_capabilities() {
        let mut voice = VoiceLiveConfig::default();
        assert!(apply_preferences_patch(
            &mut voice,
            VoicePreferencesPatch {
                model: Some("unknown-model".into()),
                ..Default::default()
            }
        )
        .is_err());
        assert!(apply_preferences_patch(
            &mut voice,
            VoicePreferencesPatch {
                persona: Some("pirate".into()),
                ..Default::default()
            }
        )
        .is_err());

        apply_preferences_patch(
            &mut voice,
            VoicePreferencesPatch {
                model: Some("gemini-4-live".into()),
                thinking_level: Some("low".into()),
                persona: Some("morris".into()),
                brain_search: Some(true),
                screen_on_request: Some(true),
                ask_agent: Some(true),
                html_prototypes: Some(true),
                desktop_control: Some(true),
                clipboard: Some(true),
                music: Some(true),
            },
        )
        .unwrap();
        assert_eq!(voice.model, "gemini-4-live");
        assert_eq!(voice.thinking_level, "low");
        assert_eq!(voice.persona, "morris");
        assert!(
            voice.brain_search
                && voice.screen_on_request
                && voice.ask_agent
                && voice.html_prototypes
                && voice.desktop_control
                && voice.clipboard
                && voice.music
        );
    }
}
