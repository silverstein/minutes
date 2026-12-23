use super::*;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::thread;

struct EnvOverride(&'static str, Option<std::ffi::OsString>);

impl EnvOverride {
    fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let guard = Self(name, std::env::var_os(name));
        std::env::set_var(name, value);
        guard
    }
}

impl Drop for EnvOverride {
    fn drop(&mut self) {
        if let Some(value) = &self.1 {
            std::env::set_var(self.0, value);
        } else {
            std::env::remove_var(self.0);
        }
    }
}

fn with_remote_home(f: impl FnOnce(&Path)) {
    crate::test_support::with_temp_home(|root| {
        // HOME alone cannot isolate a runner's XDG or explicit Minutes paths.
        // Restore overrides before releasing the shared home lock, even on panic.
        let _config = EnvOverride::set("MINUTES_CONFIG_PATH", root.join("config.toml"));
        let _data = EnvOverride::set("MINUTES_DATA_DIR", root.join(".minutes"));
        assert_eq!(Config::config_path(), root.join("config.toml"));
        f(root);
    });
}

type CapturedRequest = (String, Vec<u8>);
type ServerHandle = thread::JoinHandle<Vec<CapturedRequest>>;

const OK: &str =
    r#"{"language":"en","segments":[{"start":0.125,"end":0.75,"text":"hello from server"}]}"#;

fn read_request(stream: &mut TcpStream) -> CapturedRequest {
    // Accepted sockets can inherit the listener's nonblocking mode on
    // macOS/Windows. SO_RCVTIMEO does not make a nonblocking read wait.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let n = stream.read(&mut buffer).unwrap();
        assert_ne!(n, 0);
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if bytes.len() >= end + 4 + length {
                return (headers, bytes[end + 4..end + 4 + length].to_vec());
            }
        }
    }
}

fn server(
    replies: Vec<(u16, &'static str)>,
    mut after_request: impl FnMut(usize) + Send + 'static,
) -> (String, ServerHandle) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut requests = Vec::new();
        for (index, (status, body)) in replies.into_iter().enumerate() {
            let start = std::time::Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            start.elapsed() < Duration::from_secs(10),
                            "no request received"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("{e}"),
                }
            };
            requests.push(read_request(&mut stream));
            after_request(index);
            write!(stream, "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
        // A failure must not trigger an HTTP retry or follow a redirect.
        thread::sleep(Duration::from_millis(100));
        assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
        requests
    });
    (base, handle)
}

fn fixture(root: &Path, seconds: usize) -> (Config, PathBuf) {
    let mut config = Config::default();
    config.transcription.engine = "openai-compatible".into();
    config.output_dir = root.join("meetings");
    std::fs::create_dir_all(&config.output_dir).unwrap();
    let audio = config.output_dir.join("test-recording.wav");
    super::super::write_wav_16k_mono_to_writer(
        std::fs::File::create(&audio).unwrap(),
        &vec![0.2; seconds * 16000],
    )
    .unwrap();
    std::fs::write(audio.with_extension("md"), "---\ntitle: Test recording\ntype: meeting\ndate: 2026-01-01T12:00:00Z\nsensitivity: normal\n---\n").unwrap();
    (config, audio)
}

#[test]
fn request_reader_waits_for_delayed_body_on_nonblocking_accepted_socket() {
    // Reproduce the accepted-socket mode inherited on macOS/Windows on Linux too.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(true).unwrap();
    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        client
            .write_all(b"POST / HTTP/1.1\r\nContent-Length: 4\r\n\r\n")
            .unwrap();
        thread::sleep(Duration::from_millis(50));
        client.write_all(b"body").unwrap();
    });
    let (headers, body) = read_request(&mut stream);
    writer.join().unwrap();
    assert!(headers.starts_with("POST / HTTP/1.1"));
    assert_eq!(body, b"body");
}

#[test]
fn verbose_language_names_and_codes_report_only_known_whisper_codes() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        for (response, expected) in [
            (
                r#"{"language":"english","segments":[{"start":0,"end":0.75,"text":"hello from server"}]}"#,
                Some("en"),
            ),
            (
                r#"{"language":" Serbian ","segments":[{"start":0,"end":0.75,"text":"hello from server"}]}"#,
                Some("sr"),
            ),
            (
                r#"{"language":"YUE","segments":[{"start":0,"end":0.75,"text":"hello from server"}]}"#,
                Some("yue"),
            ),
            (
                r#"{"language":"unknown","segments":[{"start":0,"end":0.75,"text":"hello from server"}]}"#,
                None,
            ),
        ] {
            let (base, handle) = server(vec![(200, response)], |_| {});
            config.transcription.openai_compatible_base_url = base;
            config.save().unwrap();
            let result = super::super::transcribe_meeting(&audio, &config).unwrap();
            assert_eq!(handle.join().unwrap().len(), 1);
            assert_eq!(result.detected_language.as_deref(), expected);
        }
    });
}

#[test]
fn multipart_success_keeps_precise_segments_and_anonymous_filename() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        let (base, handle) = server(vec![(200, OK)], |_| {});
        config.transcription.openai_compatible_base_url = base;
        config.save().unwrap();
        let result = super::super::transcribe_meeting(&audio, &config).unwrap();
        assert_eq!(result.segments[0].start, 0.125);
        assert_eq!(result.segments[0].end, 0.75);
        assert!(result.segments[0].words.is_empty());
        assert!(result.acoustic_confidence.is_empty());
        assert_eq!(result.detected_language.as_deref(), Some("en"));
        assert_eq!(result.text, "[0:00] hello from server\n");
        let requests = handle.join().unwrap();
        assert!(requests[0]
            .0
            .starts_with("POST /v1/audio/transcriptions HTTP/1.1"));
        assert!(!requests[0].0.to_ascii_lowercase().contains("authorization"));
        let body = String::from_utf8_lossy(&requests[0].1);
        assert!(body.contains("name=\"response_format\"\r\n\r\nverbose_json"));
        assert!(body.contains("name=\"model\"\r\n\r\nwhisper-1"));
        assert!(body.contains("filename=\"audio.wav\""));
        assert!(!body.contains("test-recording"));
        assert!(requests[0].1.windows(4).any(|w| w == b"RIFF"));
    });
}

#[test]
fn chunk_limit_includes_multipart_and_offsets_use_source_samples() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 2);
        let (prefix, suffix, _) = multipart_parts(&config).unwrap();
        config.transcription.openai_compatible_max_upload_bytes =
            prefix.len() + suffix.len() + 44 + 32000;
        let (base, handle) = server(vec![(200, OK), (200, OK)], |_| {});
        config.transcription.openai_compatible_base_url = base;
        config.save().unwrap();
        let result = super::super::transcribe_meeting(&audio, &config).unwrap();
        assert_eq!(result.segments.len(), 2);
        assert_eq!(result.segments[1].start, 1.125);
        assert_eq!(result.segments[1].end, 1.75);
        assert_eq!(result.stats.audio_duration_secs, 2.0);
        for (_, body) in handle.join().unwrap() {
            assert_eq!(
                body.len(),
                config.transcription.openai_compatible_max_upload_bytes
            );
        }
    });
}

#[test]
fn missing_key_refuses_before_connect_and_does_not_echo_env_name() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        config.transcription.openai_compatible_base_url =
            format!("http://{}/v1", listener.local_addr().unwrap());
        config.transcription.openai_compatible_api_key_env =
            "MINUTES_TEST_TRANSCRIPTION_UNSET_KEY_1355".into();
        let error = super::super::transcribe(&audio, &config)
            .unwrap_err()
            .to_string();
        assert!(error.contains("environment variable is missing"));
        assert!(!error.contains("MINUTES_TEST_TRANSCRIPTION_UNSET_KEY_1355"));
        assert!(listener.accept().is_err());
    });
}

#[test]
fn http_failure_marks_job_failed_and_preserves_recording_and_both_stems() {
    with_remote_home(|root| {
        let (base, handle) = server(
            vec![(503, "provider error content must not reach logs")],
            |_| {},
        );
        let (config, job) = desktop_job(root, 1, &base);
        let audio = PathBuf::from(&job.audio_path);
        let voice = audio.with_extension("voice.wav");
        let system = audio.with_extension("system.wav");
        let original = std::fs::read(&audio).unwrap();
        config.save().unwrap();
        crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
        let failed = crate::jobs::load_job(&job.id).unwrap();
        assert_eq!(failed.state, crate::jobs::JobState::Failed);
        assert_eq!(failed.retry_count, crate::jobs::MAX_AUTO_RETRIES);
        assert!(failed.error.as_deref().unwrap().contains("HTTP 503"));
        assert!(!failed
            .error
            .as_deref()
            .unwrap()
            .contains("provider error content"));
        for path in [&audio, &voice, &system] {
            assert_eq!(std::fs::read(path).unwrap(), original);
        }
        assert_eq!(handle.join().unwrap().len(), 1);
    });
}

#[test]
fn failed_capture_reprocesses_from_archive_until_active_policy_appears() {
    with_remote_home(|root| {
        let (base, handle) = server(vec![(200, OK)], |_| {});
        let (mut config, job) = desktop_job(root, 1, &base);
        config.transcription.min_words = 1;
        config.save().unwrap();
        crate::jobs::update_job_state(&job.id, |job| job.state = crate::jobs::JobState::Failed)
            .unwrap()
            .unwrap();
        let active = crate::jobs::job_path(&job.id);
        assert!(!active.exists());
        assert!(crate::jobs::job_archive_path(&job.id).is_file());
        let audio = Path::new(&job.audio_path);
        let snapshot = authorize_audio(audio, &config).unwrap();
        let result = super::super::transcribe(&audio.with_extension("voice.wav"), &config).unwrap();
        assert!(result.text.contains("hello from server"));
        assert_eq!(handle.join().unwrap().len(), 1);

        // A requeue writes active first. Never fall back to the older grant.
        std::fs::write(&active, "invalid JSON").unwrap();
        assert!(snapshot.reauthorize(&config).is_err());
        assert!(authorize_audio(audio, &config).is_err());
        let mut restricted = job;
        restricted
            .recording_policy
            .as_mut()
            .unwrap()
            .capture_enabled = false;
        crate::jobs::write_job(&restricted).unwrap();
        assert!(authorize_audio(Path::new(&restricted.audio_path), &config).is_err());
    });
}

#[test]
fn restriction_or_unknown_policy_refuses_without_connecting() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        config.transcription.openai_compatible_base_url =
            format!("http://{}/v1", listener.local_addr().unwrap());
        let policy = audio.with_extension("md");
        let normal = std::fs::read_to_string(&policy).unwrap();
        for sensitivity in ["restricted", "future", "null", "~"] {
            std::fs::write(&policy, normal.replace("normal", sensitivity)).unwrap();
            let error = super::super::transcribe(&audio, &config)
                .unwrap_err()
                .to_string();
            assert!(error.contains("egress policy refused"));
        }
        std::fs::write(
            &policy,
            normal.replace("sensitivity: normal", "capture: none"),
        )
        .unwrap();
        assert!(super::super::transcribe(&audio, &config)
            .unwrap_err()
            .to_string()
            .contains("capture disabled"));
        std::fs::remove_file(&policy).unwrap();
        assert!(super::super::transcribe(&audio, &config).is_err());
        assert!(listener.accept().is_err());
        assert!(audio.exists());
    });
}

#[test]
fn survivor_stems_without_mov_use_capture_group_policy() {
    with_remote_home(|root| {
        for role in ["system", "voice"] {
            let (mut config, audio) = fixture(root, 1);
            let survivor = audio.with_extension(format!("{role}.wav"));
            std::fs::rename(&audio, &survivor).unwrap();
            assert!(!audio.with_extension("mov").exists());
            assert!(!survivor.with_extension("md").exists());
            let (base, handle) = server(vec![(200, OK)], |_| {});
            config.transcription.openai_compatible_base_url = base;
            config.save().unwrap();
            let result = super::super::transcribe_meeting(&survivor, &config).unwrap();
            assert_eq!(result.segments[0].text, "hello from server");
            assert_eq!(handle.join().unwrap().len(), 1);
            assert!(survivor.exists());
        }
    });
}

#[test]
fn survivor_stems_keep_group_sensitivity_capture_and_corpus_checks() {
    with_remote_home(|root| {
        for role in ["system", "voice"] {
            for case in ["restricted", "disabled", "outside_corpus", "missing"] {
                let (mut config, audio) = fixture(root, 1);
                let policy = audio.with_extension("md");
                let normal = std::fs::read_to_string(&policy).unwrap();
                let survivor = audio.with_extension(format!("{role}.wav"));
                std::fs::rename(&audio, &survivor).unwrap();
                // A stem-local normal policy must never override its group's veto.
                std::fs::write(survivor.with_extension("md"), &normal).unwrap();
                match case {
                    "restricted" => {
                        std::fs::write(&policy, normal.replace("normal", "restricted")).unwrap();
                    }
                    "disabled" => {
                        std::fs::write(
                            &policy,
                            normal.replace("sensitivity: normal", "capture: none"),
                        )
                        .unwrap();
                    }
                    "outside_corpus" => {
                        config.output_dir = root.join("another-corpus");
                        std::fs::create_dir_all(&config.output_dir).unwrap();
                    }
                    _ => std::fs::remove_file(&policy).unwrap(),
                }
                assert!(!audio.with_extension("mov").exists());
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                listener.set_nonblocking(true).unwrap();
                config.transcription.openai_compatible_base_url =
                    format!("http://{}/v1", listener.local_addr().unwrap());
                let error = super::super::transcribe_meeting(&survivor, &config)
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("egress policy refused"),
                    "{role}: {case}: {error}"
                );
                assert!(
                    matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
                );
                std::fs::remove_file(survivor.with_extension("md")).unwrap();
            }
        }
    });
}

#[test]
fn saved_meeting_stops_uploading_when_settings_change() {
    for change in ["opt-out", "destination", "key"] {
        with_remote_home(|root| {
            let (mut config, audio) = fixture(root, 2);
            let (prefix, suffix, _) = multipart_parts(&config).unwrap();
            config.transcription.openai_compatible_max_upload_bytes =
                prefix.len() + suffix.len() + 44 + 32000;
            let (base, handle) = server(vec![(200, OK)], move |_| {
                let mut live = Config::load_strict().unwrap();
                match change {
                    "opt-out" => live.transcription.engine = "whisper".into(),
                    "destination" => live
                        .transcription
                        .openai_compatible_base_url
                        .push_str("/other"),
                    _ => live.transcription.openai_compatible_api_key_env = "OTHER_KEY".into(),
                }
                live.save().unwrap();
            });
            config.transcription.openai_compatible_base_url = base;
            config.save().unwrap();
            let error = super::super::transcribe(&audio, &config).unwrap_err();
            assert!(
                error.to_string().contains("remote settings changed"),
                "{change}: {error}"
            );
            assert_eq!(handle.join().unwrap().len(), 1);
        });
    }
}

#[test]
fn relative_paths_bind_to_the_same_active_and_archived_job() {
    with_remote_home(|_| {
        // Keep the process working directory unchanged for other test threads.
        let dir = tempfile::tempdir_in(".").unwrap();
        let data = dir.path().canonicalize().unwrap();
        let _data = EnvOverride::set("MINUTES_DATA_DIR", &data);
        let (config, job) = desktop_job(&data, 1, "http://127.0.0.1:8123/v1");
        config.save().unwrap();
        let relative = Path::new(dir.path().file_name().unwrap())
            .join("jobs")
            .join(Path::new(&job.audio_path).file_name().unwrap());
        assert!(relative.is_relative());
        authorize_audio(&relative, &config).unwrap();
        crate::jobs::update_job_state(&job.id, |job| job.state = crate::jobs::JobState::Failed)
            .unwrap()
            .unwrap();
        authorize_audio(&relative.with_extension("voice.wav"), &config).unwrap();
    });
}

#[test]
fn policy_is_rechecked_between_chunks() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 2);
        let (prefix, suffix, _) = multipart_parts(&config).unwrap();
        config.transcription.openai_compatible_max_upload_bytes =
            prefix.len() + suffix.len() + 44 + 32000;
        let path = audio.with_extension("md");
        let (base, handle) = server(vec![(200, OK)], move |_| {
            let content = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, content.replace("normal", "restricted")).unwrap();
        });
        config.transcription.openai_compatible_base_url = base;
        config.save().unwrap();
        let error = super::super::transcribe(&audio, &config)
            .unwrap_err()
            .to_string();
        assert!(error.contains("egress policy changed"));
        assert_eq!(handle.join().unwrap().len(), 1);
    });
}

#[test]
fn auto_never_selects_remote_and_live_stays_local() {
    let mut config = Config::default();
    config.transcription.openai_compatible_base_url = "https://provider.invalid/v1".into();
    for compiled in [false, true] {
        for apple in [false, true] {
            for plugin in [false, true] {
                for model in [false, true] {
                    let resolution = super::super::resolve_auto_transcription_engine(
                        compiled, apple, plugin, model,
                    );
                    assert_ne!(resolution.engine, "openai-compatible");
                }
            }
        }
    }
    assert_ne!(
        super::super::effective_batch_engine(&config),
        "openai-compatible"
    );
    config.transcription.engine = "openai-compatible".into();
    assert_eq!(config.effective_live_transcript_backend(), "whisper");
    for private_audio in [false, true] {
        assert!(super::super::should_bypass_meeting_chunk_rotation(
            &config,
            private_audio
        ));
    }
    assert_eq!(
        super::super::effective_batch_engine(&config),
        "openai-compatible"
    );
}

#[test]
fn remote_health_and_disclosure_name_only_the_host() {
    let mut config = Config::default();
    config.transcription.engine = "openai-compatible".into();
    config.transcription.openai_compatible_base_url = "https://provider.invalid/v1".into();
    let item = crate::health::model_status(&config);
    assert_eq!(item.state, "attention");
    assert!(item.detail.contains("remote"));
    assert!(item.detail.contains("provider.invalid"));
    assert!(config.recording_disclosure().contains("provider.invalid"));
    assert!(!config
        .recording_disclosure()
        .contains("locally on my device"));
    config.transcription.openai_compatible_base_url =
        "https://secret@provider.invalid/v1?key=secret".into();
    assert!(!remote_transcription_notice(&config).contains("secret"));
    assert!(remote_transcription_status(&config).is_err());
}

#[test]
fn redirect_and_invalid_segments_fail_without_retry() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        for (status, response) in [
            (307, OK),
            (
                200,
                r#"{"segments":[{"start":0,"end":99,"text":"invalid"}]}"#,
            ),
            (200, "invalid JSON"),
        ] {
            let (base, handle) = server(vec![(status, response)], |_| {});
            config.transcription.openai_compatible_base_url = base;
            config.save().unwrap();
            assert!(super::super::transcribe(&audio, &config).is_err());
            assert_eq!(handle.join().unwrap().len(), 1);
            assert!(audio.exists());
        }
    });
}

#[test]
fn bearer_key_is_read_only_from_named_env_and_never_persisted_or_echoed() {
    with_remote_home(|root| {
        const NAME: &str = "MINUTES_TEST_TRANSCRIPTION_KEY_1355";
        const KEY: &str = "synthetic-test-key-not-a-credential";
        let _key = EnvOverride::set(NAME, KEY);
        let (base, handle) = server(vec![(401, KEY)], |_| {});
        let (mut config, job) = desktop_job(root, 1, &base);
        config.transcription.openai_compatible_api_key_env = NAME.into();
        config.save().unwrap();
        crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
        let failed = crate::jobs::load_job(&job.id).unwrap();
        assert_eq!(failed.state, crate::jobs::JobState::Failed);
        assert_eq!(failed.retry_count, crate::jobs::MAX_AUTO_RETRIES);
        assert!(failed.error.as_deref().unwrap().contains("HTTP 401"));
        assert!(!serde_json::to_string(&failed).unwrap().contains(KEY));
        assert!(!toml::to_string(&config).unwrap().contains(KEY));
        let requests = handle.join().unwrap();
        assert!(requests[0]
            .0
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {KEY}")));
        assert!(!String::from_utf8_lossy(&requests[0].1).contains(KEY));
        let (mut config, audio) = fixture(root, 1);
        config.transcription.openai_compatible_api_key_env = NAME.into();
        config.transcription.min_words = 1;
        let (base, handle) = server(
            vec![(
                200,
                r#"{"segments":[{"start":0,"end":0.5,"text":"echo synthetic-test-key-not-a-credential"}]}"#,
            )],
            |_| {},
        );
        config.transcription.openai_compatible_base_url = base;
        config.save().unwrap();
        let result = super::super::transcribe(&audio, &config);
        assert!(
            result.is_err(),
            "successful credential echoes must be rejected"
        );
        let error = result.unwrap_err().to_string();
        assert!(error.contains("credential echo"));
        assert!(!error.contains(KEY));
        assert_eq!(handle.join().unwrap().len(), 1);
    });
}

#[test]
fn crashed_remote_job_is_not_automatically_reuploaded() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        let job = crate::jobs::enqueue_capture_job(
            crate::CaptureMode::Meeting,
            None,
            audio.clone(),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        // Simulate a dead upload worker with the budget persisted before POST.
        crate::jobs::update_job_state(&job.id, |job| {
            job.state = crate::jobs::JobState::Transcribing;
            job.owner_pid = Some(99_999_999);
            job.retry_count = crate::jobs::MAX_AUTO_RETRIES;
        })
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        config.transcription.openai_compatible_base_url =
            format!("http://{}/v1", listener.local_addr().unwrap());
        config.save().unwrap();
        crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
        assert_eq!(
            crate::jobs::load_job(&job.id).unwrap().state,
            crate::jobs::JobState::Failed
        );
        assert!(listener.accept().is_err());
        assert!(audio.exists());
    });
}

#[test]
fn config_round_trips_opt_in_settings_and_defaults_stay_local() {
    let mut config = Config::default();
    assert_eq!(config.transcription.engine, "auto");
    assert_eq!(
        config.transcription.openai_compatible_max_upload_bytes,
        25_000_000
    );
    config.transcription.engine = "openai-compatible".into();
    config.transcription.openai_compatible_base_url = "https://provider.invalid/v1".into();
    config.transcription.openai_compatible_model = "test-model".into();
    config.transcription.openai_compatible_api_key_env = "TRANSCRIPTION_API_KEY".into();
    config.transcription.openai_compatible_max_upload_bytes = 12_000_000;
    let loaded: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(loaded.transcription.engine, "openai-compatible");
    assert_eq!(loaded.transcription.openai_compatible_model, "test-model");
    assert_eq!(
        loaded.transcription.openai_compatible_api_key_env,
        "TRANSCRIPTION_API_KEY"
    );
    assert_eq!(
        loaded.transcription.openai_compatible_max_upload_bytes,
        12_000_000
    );
}

// Same metadata writer and queue entry used by desktop/CLI capture. No
// Markdown exists under jobs/, including for the independently moved stems.
fn desktop_job(root: &Path, seconds: usize, base: &str) -> (Config, crate::jobs::ProcessingJob) {
    desktop_job_with_metadata_edit(root, seconds, base, |_| {})
}

fn desktop_job_with_metadata_edit(
    root: &Path,
    seconds: usize,
    base: &str,
    edit: impl FnOnce(&Path),
) -> (Config, crate::jobs::ProcessingJob) {
    let (mut config, audio) = fixture(root, seconds);
    if base.is_empty() {
        config.transcription.engine = "whisper".into();
    }
    config.transcription.openai_compatible_base_url = base.into();
    let current = crate::pid::current_wav_path();
    std::fs::create_dir_all(current.parent().unwrap()).unwrap();
    std::fs::rename(&audio, &current).unwrap();
    std::fs::remove_file(audio.with_extension("md")).unwrap();
    let bytes = std::fs::read(&current).unwrap();
    for role in ["voice.wav", "system.wav"] {
        std::fs::write(current.with_extension(role), &bytes).unwrap();
    }
    let started = chrono::Local::now();
    crate::pid::write_recording_metadata_with_context(crate::CaptureMode::Meeting, None, &config)
        .unwrap();
    edit(&crate::pid::recording_meta_path());
    let job = crate::jobs::queue_live_capture(
        crate::CaptureMode::Meeting,
        None,
        &current,
        None,
        None,
        Some(started),
        Some(chrono::Local::now()),
        None,
        None,
        None,
    )
    .unwrap();
    assert!(!Path::new(&job.audio_path).with_extension("md").exists());
    (config, job)
}

#[test]
fn queued_upload_requires_capture_and_current_destination() {
    for case in [
        "local_capture",
        "changed_destination",
        "opt_out",
        "live_destination_changed",
        "broken_config",
    ] {
        with_remote_home(|root| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}/v1", listener.local_addr().unwrap());
            let mut worker = Config::default();
            worker.transcription.engine = "openai-compatible".into();
            worker.transcription.openai_compatible_base_url = base.clone();
            let captured = match case {
                "local_capture" => "",
                "changed_destination" => "http://127.0.0.1:8123/other",
                _ => &base,
            };
            let (_, job) = desktop_job(root, 1, captured);
            let mut current = worker.clone();
            if case == "opt_out" {
                current.transcription.engine = "whisper".into();
            }
            if case == "live_destination_changed" {
                current
                    .transcription
                    .openai_compatible_base_url
                    .push_str("/other");
            }
            current.save().unwrap();
            if case == "broken_config" {
                std::fs::write(Config::config_path(), "[").unwrap();
            }
            crate::jobs::process_pending_jobs(&worker, |_| {}).unwrap();
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
                "{case}"
            );
            let failed = crate::jobs::load_job(&job.id).unwrap();
            assert!(
                failed.error.unwrap().contains("egress policy refused"),
                "{case}"
            );
            assert!(Path::new(&job.audio_path).exists());
        });
    }
}

#[cfg(unix)]
#[test]
fn linked_audio_or_stems_are_refused_before_decode() {
    with_remote_home(|root| {
        let (config, audio) = fixture(root, 1);
        let other = root.join("other.wav");
        std::fs::copy(&audio, &other).unwrap();
        for path in [
            audio.with_extension("voice.wav"),
            audio.with_extension("system.wav"),
            audio.clone(),
        ] {
            if path == audio {
                std::fs::remove_file(&path).unwrap();
            }
            std::os::unix::fs::symlink(&other, &path).unwrap();
            assert!(authorize_audio(&audio, &config).is_err(), "{path:?}");
            std::fs::remove_file(&path).unwrap();
        }
    });
}

#[test]
fn desktop_job_with_stems_uploads_and_writes_source_offsets_without_markdown() {
    with_remote_home(|root| {
        let (base, handle) = server(vec![(200, OK); 4], |_| {});
        let (mut config, job) = desktop_job(root, 2, &base);
        assert_eq!(
            job.recording_policy.unwrap().sensitivity,
            crate::markdown::Sensitivity::Normal
        );
        let (prefix, suffix, _) = multipart_parts(&config).unwrap();
        config.transcription.openai_compatible_max_upload_bytes =
            prefix.len() + suffix.len() + 44 + 32000;

        config.summarization.engine = "none".into();
        config.diarization.engine = "none".into();
        config.save().unwrap();
        crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
        let completed = crate::jobs::load_job(&job.id).unwrap();
        assert_eq!(
            completed.state,
            crate::jobs::JobState::Complete,
            "{:?}",
            completed.error
        );
        let transcript = std::fs::read_to_string(completed.output_path.unwrap()).unwrap();
        for source in ["MICROPHONE", "SYSTEM"] {
            for offset in ["0:00", "0:01"] {
                assert!(
                    transcript.contains(&format!("[{source} {offset}] hello from server")),
                    "{}",
                    transcript
                );
            }
        }
        let requests = handle.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests
            .iter()
            .all(|(_, body)| body.windows(4).any(|w| w == b"RIFF")));
    });
}

#[test]
fn desktop_restricted_disabled_and_unknown_jobs_send_zero_requests() {
    with_remote_home(|root| {
        for case in [
            "sensitive",
            "restricted",
            "disabled",
            "missing",
            "malformed",
            "unreadable",
            "saved_restricted",
            "saved_disabled",
        ] {
            if case == "sensitive" {
                crate::sensitive::start(Some("Synthetic restricted session")).unwrap();
            } else if case == "malformed" {
                std::fs::write(crate::sensitive::session_path(), "invalid JSON").unwrap();
            } else if case == "unreadable" {
                std::fs::create_dir_all(crate::sensitive::session_path()).unwrap();
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}/v1", listener.local_addr().unwrap());
            let (config, mut job) = desktop_job(root, 1, &base);
            match case {
                "restricted" => {
                    job.recording_policy.as_mut().unwrap().sensitivity =
                        crate::markdown::Sensitivity::Restricted
                }
                "disabled" => job.recording_policy.as_mut().unwrap().capture_enabled = false,
                "missing" => job.recording_policy = None,
                "sensitive" => assert!(!job.recording_policy.as_ref().unwrap().capture_enabled),
                "saved_restricted" | "saved_disabled" => {
                    let path = config.output_dir.join("saved.md");
                    let policy = if case == "saved_restricted" {
                        "sensitivity: restricted"
                    } else {
                        "capture: none"
                    };
                    std::fs::write(&path, format!("---\ntitle: Synthetic saved recording\ntype: meeting\ndate: 2026-01-01T12:00:00Z\n{policy}\n---\n")).unwrap();
                    job.output_path = Some(path.display().to_string());
                }
                _ => assert!(job.recording_policy.is_none()),
            }
            crate::jobs::write_job(&job).unwrap();
            // Restriction persists even after the sensitive session has ended.
            if case == "unreadable" {
                std::fs::remove_dir(crate::sensitive::session_path()).unwrap();
            } else {
                let _ = std::fs::remove_file(crate::sensitive::session_path());
            }
            config.save().unwrap();
            crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
            let failed = crate::jobs::load_job(&job.id).unwrap();
            assert_eq!(failed.state, crate::jobs::JobState::Failed, "{case}");
            assert!(
                failed.error.unwrap().contains("egress policy refused"),
                "{case}"
            );
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
                "{case}"
            );
            for extension in ["wav", "voice.wav", "system.wav"] {
                assert!(Path::new(&job.audio_path)
                    .with_extension(extension)
                    .exists());
            }
        }
    });
}

#[test]
fn opting_out_after_first_upload_stops_the_next_stem() {
    with_remote_home(|root| {
        let (base, handle) = server(vec![(200, OK)], |_| {
            let mut current = Config::load_strict().unwrap();
            current.transcription.engine = "whisper".into();
            current.save().unwrap();
        });
        let (config, job) = desktop_job(root, 1, &base);
        config.save().unwrap();
        crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
        let failed = crate::jobs::load_job(&job.id).unwrap();
        assert_eq!(failed.state, crate::jobs::JobState::Failed);
        assert!(failed.error.unwrap().contains("remote settings changed"));
        assert_eq!(handle.join().unwrap().len(), 1);
    });
}

#[test]
fn desktop_job_policy_is_rechecked_before_next_chunk_and_stem() {
    with_remote_home(|root| {
        for seconds in [1, 2] {
            let (tx, rx) = std::sync::mpsc::channel::<String>();
            let (base, handle) = server(vec![(200, OK)], move |_| {
                let mut job = crate::jobs::load_job(&rx.recv().unwrap()).unwrap();
                job.recording_policy.as_mut().unwrap().sensitivity =
                    crate::markdown::Sensitivity::Restricted;
                crate::jobs::write_job(&job).unwrap();
            });
            let (mut config, job) = desktop_job(root, seconds, &base);
            tx.send(job.id.clone()).unwrap();
            let (prefix, suffix, _) = multipart_parts(&config).unwrap();
            config.transcription.openai_compatible_max_upload_bytes =
                prefix.len() + suffix.len() + 44 + 32000;
            config.save().unwrap();
            crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
            let failed = crate::jobs::load_job(&job.id).unwrap();
            assert_eq!(failed.state, crate::jobs::JobState::Failed);
            assert!(failed.error.unwrap().contains("egress policy changed"));
            assert_eq!(handle.join().unwrap().len(), 1);
        }
    });
}

#[test]
fn desktop_stale_missing_or_mismatched_capture_metadata_is_unknown() {
    with_remote_home(|root| {
        for case in ["stale", "missing", "mode", "context", "malformed"] {
            let (mut config, job) =
                desktop_job_with_metadata_edit(root, 1, "http://localhost:8000/v1", |path| {
                    let mut metadata: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    match case {
                        "stale" => metadata["policy_recorded_at"] = "2000-01-01T00:00:00Z".into(),
                        "missing" => {
                            metadata.as_object_mut().unwrap().remove("recording_policy");
                        }
                        "mode" => metadata["mode"] = "quick-thought".into(),
                        "context" => metadata["context_session_id"] = "another-capture".into(),
                        _ => metadata["recording_policy"]["sensitivity"] = "unknown".into(),
                    }
                    std::fs::write(path, serde_json::to_vec(&metadata).unwrap()).unwrap();
                });
            assert!(job.recording_policy.is_none(), "{case}");
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            config.transcription.openai_compatible_base_url =
                format!("http://{}/v1", listener.local_addr().unwrap());
            config.save().unwrap();
            crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
            let failed = crate::jobs::load_job(&job.id).unwrap();
            assert_eq!(failed.state, crate::jobs::JobState::Failed);
            assert!(failed.error.unwrap().contains("restriction is unknown"));
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            );
        }
    });
}

#[test]
fn no_speech_is_an_empty_source_and_other_stem_completes() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        let (base, handle) = server(vec![(200, r#"{"segments":[]}"#)], |_| {});
        config.transcription.openai_compatible_base_url = base;
        config.save().unwrap();
        assert!(matches!(
            super::super::transcribe(&audio, &config),
            Err(TranscribeError::EmptyTranscript(_))
        ));
        assert_eq!(handle.join().unwrap().len(), 1);

        let (base, handle) = server(vec![(200, r#"{"segments":[]}"#), (200, OK)], |_| {});
        let (mut config, job) = desktop_job(root, 1, &base);
        config.summarization.engine = "none".into();
        config.diarization.engine = "none".into();
        config.save().unwrap();
        crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
        let completed = crate::jobs::load_job(&job.id).unwrap();
        assert_eq!(
            completed.state,
            crate::jobs::JobState::Complete,
            "{:?}",
            completed.error
        );
        let transcript = std::fs::read_to_string(completed.output_path.unwrap()).unwrap();
        assert!(transcript.contains("[SYSTEM 0:00] hello from server"));
        assert!(!transcript.contains("[MICROPHONE"));
        assert_eq!(handle.join().unwrap().len(), 2);
    });
}

#[test]
fn standalone_live_promotion_carries_capture_policy() {
    with_remote_home(|root| {
        let (mut config, audio) = fixture(root, 1);
        std::fs::remove_file(audio.with_extension("md")).unwrap();
        let (base, handle) = server(vec![(200, OK)], |_| {});
        config.transcription.openai_compatible_base_url = base;
        let capture_policy = crate::sensitive::recording_policy(&config);
        let job = crate::jobs::enqueue_preserved_capture_job(
            crate::CaptureMode::LiveTranscript,
            None,
            &audio,
            None,
            None,
            Some(chrono::Local::now()),
            Some(chrono::Local::now()),
            None,
            None,
            None,
            capture_policy,
        )
        .unwrap();
        assert!(job.recording_policy.is_some());
        assert_eq!(
            crate::jobs::load_job(&job.id).unwrap().recording_policy,
            job.recording_policy
        );
        config.summarization.engine = "none".into();
        config.diarization.engine = "none".into();
        config.save().unwrap();
        crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
        let completed = crate::jobs::load_job(&job.id).unwrap();
        assert_eq!(
            completed.state,
            crate::jobs::JobState::Complete,
            "{:?}",
            completed.error
        );
        assert!(std::fs::read_to_string(completed.output_path.unwrap())
            .unwrap()
            .contains("hello from server"));
        assert!(audio.exists(), "live archive must survive promotion");
        assert_eq!(handle.join().unwrap().len(), 1);
    });
}

#[test]
fn standalone_live_promotion_keeps_restricted_and_unknown_capture_policy() {
    with_remote_home(|root| {
        for case in ["restricted", "malformed", "unreadable"] {
            let (mut config, audio) = fixture(root, 1);
            std::fs::remove_file(audio.with_extension("md")).unwrap();
            match case {
                "restricted" => {
                    crate::sensitive::start(Some("Synthetic live session")).unwrap();
                }
                "malformed" => {
                    std::fs::write(crate::sensitive::session_path(), "invalid JSON").unwrap()
                }
                _ => std::fs::create_dir_all(crate::sensitive::session_path()).unwrap(),
            }
            let capture_policy = crate::sensitive::recording_policy(&config);
            // Ending the session must not reclassify the already captured audio.
            if case == "unreadable" {
                std::fs::remove_dir(crate::sensitive::session_path()).unwrap();
            } else {
                std::fs::remove_file(crate::sensitive::session_path()).unwrap();
            }
            let job = crate::jobs::enqueue_preserved_capture_job(
                crate::CaptureMode::LiveTranscript,
                None,
                &audio,
                None,
                None,
                Some(chrono::Local::now()),
                Some(chrono::Local::now()),
                None,
                None,
                None,
                capture_policy.clone(),
            )
            .unwrap();
            assert_eq!(job.recording_policy, capture_policy, "{case}");
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            config.transcription.openai_compatible_base_url =
                format!("http://{}/v1", listener.local_addr().unwrap());
            config.save().unwrap();
            crate::jobs::process_pending_jobs(&config, |_| {}).unwrap();
            let failed = crate::jobs::load_job(&job.id).unwrap();
            assert_eq!(failed.state, crate::jobs::JobState::Failed, "{case}");
            assert!(
                failed.error.unwrap().contains("egress policy refused"),
                "{case}"
            );
            assert!(
                matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            );
            assert!(audio.exists());
            assert!(Path::new(&job.audio_path).exists());
        }
    });
}
