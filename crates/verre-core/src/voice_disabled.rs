use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use verre_agent_api::{AgentError, Result};
use verre_proto::rpc::{
    ErrorCode, ServerEvent, VoiceCleanupParams, VoiceCleanupResult, VoiceSettings, VoiceStatus,
    VoiceTranscribeParams, VoiceTranscribeResult,
};

use crate::{bad_request, internal, locations::Moved};

const MAX_TERMS: usize = 500;

#[derive(Default)]
pub(crate) struct VoiceManager {
    _private: (),
}

impl VoiceManager {
    pub(crate) fn status(&self, _root: &Path, settings: &VoiceSettings) -> VoiceStatus {
        VoiceStatus {
            supported: false,
            installed: false,
            installing: false,
            ready: false,
            mode: "uninstalled".into(),
            model_name: String::new(),
            download_bytes: 0,
            installed_bytes: 0,
            error: None,
            active_model_id: settings.model_id.clone().unwrap_or_default(),
            models: Vec::new(),
            language_hint: false,
            cleanup: false,
            accelerator: "cpu".into(),
            accelerator_label: "CPU".into(),
            accelerator_verified: false,
            accelerator_warning: None,
            vad_installed: false,
            cleanup_mode: settings
                .cleanup_mode
                .clone()
                .unwrap_or_else(|| "off".into()),
            cleanup_provider: settings
                .cleanup_provider
                .clone()
                .unwrap_or_else(|| "local".into()),
            cleanup_supported: false,
            cleanup_installed: false,
            cleanup_download_bytes: 0,
            cleanup_installed_bytes: 0,
            cleanup_model_name: String::new(),
        }
    }

    pub(crate) async fn install<F>(
        &self,
        _root: impl Fn() -> Result<PathBuf> + Send + Sync + 'static,
        _settings: &VoiceSettings,
        _model_id: Option<&str>,
        _publish: F,
    ) -> Result<VoiceStatus>
    where
        F: Fn(ServerEvent) + Send + Sync + 'static,
    {
        Err(voice_disabled())
    }

    pub(crate) async fn uninstall(
        &self,
        _root: impl FnOnce() -> Result<PathBuf>,
        _settings: &VoiceSettings,
        _model_id: Option<&str>,
    ) -> Result<VoiceStatus> {
        Err(voice_disabled())
    }

    pub(crate) async fn unload(&self) {}

    pub(crate) async fn relocate<F>(
        &self,
        move_files: impl FnOnce(&mut dyn FnMut(u64, u64)) -> Result<Option<Moved>> + Send + 'static,
        publish: F,
    ) -> Result<Option<Moved>>
    where
        F: Fn(ServerEvent) + Send + Sync + 'static,
    {
        let publish = Arc::new(publish);
        let report = Arc::clone(&publish);
        let result = tokio::task::spawn_blocking(move || {
            let mut reported = 0;
            move_files(&mut |copied, total| {
                if copied.saturating_sub(reported) >= 16 << 20 || copied == total {
                    reported = copied;
                    report(ServerEvent::VoiceProgress {
                        stage: "moving".into(),
                        downloaded_bytes: copied,
                        total_bytes: total,
                        done: false,
                        error: None,
                    });
                }
            })
        })
        .await
        .map_err(internal)
        .and_then(|result| result);
        if result.as_ref().is_ok_and(Option::is_none) {
            return result;
        }
        publish(ServerEvent::VoiceProgress {
            stage: "moving".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            done: true,
            error: result.as_ref().err().map(|error| error.message.clone()),
        });
        result
    }

    pub(crate) async fn evict_idle(&self, _max_idle: Duration) {}

    pub(crate) fn warmup(
        &self,
        _root: PathBuf,
        _settings: VoiceSettings,
        _context_terms: Option<Vec<String>>,
    ) {
    }

    pub(crate) async fn transcribe(
        &self,
        _root: impl FnOnce() -> Result<PathBuf>,
        _settings: &VoiceSettings,
        _params: VoiceTranscribeParams,
    ) -> Result<VoiceTranscribeResult> {
        Err(voice_disabled())
    }

    pub(crate) async fn cleanup(
        &self,
        _root: impl FnOnce() -> Result<PathBuf>,
        _settings: &VoiceSettings,
        params: VoiceCleanupParams,
    ) -> Result<VoiceCleanupResult> {
        if params.mode.as_deref() == Some("off") || params.text.trim().is_empty() {
            return Ok(VoiceCleanupResult {
                text: params.text,
                changed: false,
                fallback_reason: None,
            });
        }
        Err(voice_disabled())
    }
}

pub(crate) fn engine_name(_settings: &VoiceSettings) -> String {
    "disabled".into()
}

pub(crate) fn audio_level(_base64: &str) -> Option<(u64, f32)> {
    None
}

pub(crate) fn cleanup_stale_temp(_root: &Path, _min_age: Option<Duration>) {}

pub(crate) fn fold_legacy_terms(voice: &mut VoiceSettings) {
    for (spoken, written) in std::mem::take(&mut voice.replacements) {
        let line = format!("{} = {}", spoken.trim().replace('=', "\\="), written.trim());
        if !voice.terms.contains(&line) {
            voice.terms.push(line);
        }
    }
}

pub(crate) fn validate_settings(previous: &VoiceSettings, voice: &VoiceSettings) -> Result<()> {
    if voice.terms != previous.terms && voice.terms.len() > MAX_TERMS {
        return Err(bad_request(format!(
            "Voice terms are limited to {MAX_TERMS} lines"
        )));
    }
    validate_url("transcription", &voice.endpoint_url)?;
    validate_url("cleanup", &voice.cleanup_url)
}

pub(crate) fn engine_changed(previous: &VoiceSettings, current: &VoiceSettings) -> bool {
    previous.model_id != current.model_id
        || previous.language != current.language
        || previous.terms != current.terms
        || previous.developer_terms != current.developer_terms
        || previous.endpoint_url != current.endpoint_url
}

fn validate_url(name: &str, value: &Option<String>) -> Result<()> {
    let Some(raw) = value.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let url = reqwest::Url::parse(raw)
        .map_err(|error| bad_request(format!("Invalid voice {name} URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad_request(format!(
            "Voice {name} URL must use http or https"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad_request(format!(
            "Voice {name} URL must not contain embedded credentials"
        )));
    }
    Ok(())
}

fn voice_disabled() -> AgentError {
    AgentError::new(
        ErrorCode::BadRequest,
        "Voice transcription is not enabled in this build",
    )
}
