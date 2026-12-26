//! Tells the user about changes in system-audio capture.

use super::engine::Notice;

/// Say what happened in the terminal, in the trace, and in the log file. The
/// desktop app has only the log file.
pub(super) fn report(notice: &Notice) {
    let (level, step, message) = match notice {
        Notice::Interrupted { reason } => (
            "warn",
            "system_audio_interrupted",
            format!("System audio capture was interrupted ({reason}). Reconnecting. The recording continues."),
        ),
        Notice::Following { device } => (
            "info",
            "system_audio_route_changed",
            format!("System audio capture now follows \"{device}\"."),
        ),
        Notice::AlsoFollowing { device } => (
            "info",
            "system_audio_communications_route",
            format!("Windows plays calls on \"{device}\", so system audio capture records that device too."),
        ),
        Notice::NoOutputDevice => (
            "warn",
            "system_audio_no_output_device",
            "Windows has no audio output device. The call side of the recording is silent until one is connected.".into(),
        ),
        Notice::Lost { reason } => (
            "error",
            "system_audio_lost",
            format!("System audio cannot be recorded now: {reason}. The call side of the recording is silent until it works again. Minutes keeps trying."),
        ),
        Notice::CommunicationsLost { reason } => (
            "error",
            "system_audio_communications_lost",
            format!("The Windows communications device cannot be recorded: {reason}. A call that plays there is missing from the recording. Minutes keeps trying."),
        ),
        Notice::Overruns { count } => (
            "warn",
            "system_audio_overruns",
            format!("System audio has {count} short gaps, because the computer was too busy. They are silence in the recording."),
        ),
        Notice::ChunksDropped { count } => (
            "warn",
            "system_audio_chunks_dropped",
            format!("{count} chunks (100 ms each) of system audio were dropped because the recorder could not keep up. They are silence in the recording."),
        ),
    };
    crate::capture::report_call_capture(level, step, &message);
}
