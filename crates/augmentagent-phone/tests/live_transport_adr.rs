//! #1592: the live-transport ADR is the record for the phone transport choice.
//! These checks fail if the selected bridge, its dated primary sources, the
//! negotiated-codec limit or the default-off rollout boundary stops being
//! documented, so the decision cannot silently drift into Agent Connect, SIP
//! or production OpenAI Live enablement.
const ADR: &str = include_str!("../../../docs/phone/adr/1592-live-transport.md");

/// Markdown soft-wraps sentences across lines, so flatten before splitting.
fn sentences() -> Vec<String> {
    ADR.replace('\n', " ")
        .split(". ")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn has_iso_date(line: &str) -> bool {
    line.as_bytes().windows(10).any(|w| {
        w[..4].iter().all(u8::is_ascii_digit)
            && w[4] == b'-'
            && w[5..7].iter().all(u8::is_ascii_digit)
            && w[7] == b'-'
            && w[8..].iter().all(u8::is_ascii_digit)
    })
}

#[test]
fn adr_records_required_decision_headings() {
    for heading in [
        "## Decision",
        "## Rollout boundary",
        "## Account prerequisites",
        "## Alternatives and evidence",
        "## Wire and authority contract",
        "## Playback, interruption and failure mapping",
        "## Primary sources",
    ] {
        assert!(
            ADR.lines().any(|line| line.starts_with(heading)),
            "ADR is missing the {heading} section"
        );
    }
}

#[test]
fn adr_selects_media_streams_to_live_websocket_bridge() {
    for required in [
        "direct Twilio Media Streams to OpenAI Live WebSocket bridge",
        "outbound",
        "Agent Connect is not a dependency",
        "SIP is not selected",
    ] {
        assert!(ADR.contains(required), "ADR must state: {required}");
    }
}

#[test]
fn adr_excludes_webrtc_for_the_twilio_bridge() {
    for required in [
        "WebRTC is not used for the Twilio WebSocket bridge",
        "not a general rejection of WebRTC",
    ] {
        assert!(ADR.contains(required), "ADR must state: {required}");
    }
}

#[test]
fn adr_limits_codec_passthrough_to_mutually_negotiated_pcmu() {
    assert!(
        sentences().iter().any(|s| {
            s.contains("passthrough")
                && s.contains("PCMU")
                && s.contains("mutually negotiated")
                && s.contains("8 kHz")
        }),
        "ADR must limit codec passthrough to mutually negotiated PCMU at 8 kHz"
    );
}

#[test]
fn adr_keeps_conversation_relay_default_and_live_opt_in() {
    for required in [
        "ConversationRelay remains the production default",
        "disabled by default",
        "explicit opt-in",
        "No production enablement",
    ] {
        assert!(ADR.contains(required), "ADR must state: {required}");
    }
    for drift in [
        "default to openai_live",
        "openai_live by default",
        "enabled by default",
        "production default is openai_live",
    ] {
        assert!(!ADR.contains(drift), "ADR must not enable the Live backend: {drift}");
    }
    for sentence in sentences() {
        let selects_live = sentence.contains("openai_live") || sentence.contains("Live backend");
        if selects_live && sentence.contains("default") {
            assert!(
                sentence.contains("ConversationRelay"),
                "backend-selection statement must keep ConversationRelay the default: {sentence}"
            );
        }
    }
}

#[test]
fn adr_records_identity_playback_and_failure_mapping() {
    for required in [
        "VoiceBackend",
        "PhoneService::connection_twiml",
        "X-Twilio-Signature",
        "MediaStream",
        "durable relay claim",
        "A returned `mark` confirms buffer drain, not audible playback",
        "A `clear` cancels queued playback",
        "Terminal bridge failures close the socket",
        "no transport closure establishes an owner hangup",
    ] {
        assert!(ADR.contains(required), "ADR must state: {required}");
    }
}

#[test]
fn adr_cites_dated_primary_sources() {
    let sources = ADR
        .split("## Primary sources")
        .nth(1)
        .expect("primary sources section");
    for url in [
        "https://developers.openai.com/api/docs/guides/live-partner-integrations",
        "https://developers.openai.com/api/docs/guides/voice-sip",
    ] {
        let bullet = sources
            .lines()
            .find(|line| line.starts_with("- [") && line.contains(url))
            .unwrap_or_else(|| panic!("ADR must link {url}"));
        assert!(
            has_iso_date(bullet),
            "primary source needs a checked date: {bullet}"
        );
    }
}
