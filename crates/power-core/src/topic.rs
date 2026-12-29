//! MQTT topic grammar for legacy compatibility and canonical v2 topics.

pub const LEGACY_TELEMETRY_TOPIC: &str = "power meter/data";
pub const LEGACY_ALERT_TOPIC: &str = "alert pemadaman/gedung";
pub const TOPIC_PREFIX: &str = "pm";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicRoute {
    Telemetry { site: String, gateway: String },
    Alert { site: String, gateway: String },
    Status { site: String, gateway: String },
    Event { site: String, gateway: String },
    ConfigAck { site: String, gateway: String },
    OtaProgress { site: String, gateway: String },
    CmdConfig { site: String, gateway: String },
    CmdOta { site: String, gateway: String },
    CmdReboot { site: String, gateway: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedTopic {
    Canonical(TopicRoute),
    LegacyTelemetry,
    LegacyAlert,
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn parse_topic(topic: &str) -> Option<ParsedTopic> {
    match topic {
        LEGACY_TELEMETRY_TOPIC => return Some(ParsedTopic::LegacyTelemetry),
        LEGACY_ALERT_TOPIC => return Some(ParsedTopic::LegacyAlert),
        _ => {}
    }
    let parts: Vec<&str> = topic.split('/').collect();
    if parts.len() < 4 || parts[0] != TOPIC_PREFIX {
        return None;
    }
    let site = parts[1];
    let gateway = parts[2];
    if !valid_segment(site) || !valid_segment(gateway) {
        return None;
    }
    let rest = &parts[3..];
    let route = match rest {
        ["telemetry"] => TopicRoute::Telemetry {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["alert"] => TopicRoute::Alert {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["status"] => TopicRoute::Status {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["event"] => TopicRoute::Event {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["config", "ack"] => TopicRoute::ConfigAck {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["ota", "progress"] => TopicRoute::OtaProgress {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["cmd", "config"] => TopicRoute::CmdConfig {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["cmd", "ota"] => TopicRoute::CmdOta {
            site: site.into(),
            gateway: gateway.into(),
        },
        ["cmd", "reboot"] => TopicRoute::CmdReboot {
            site: site.into(),
            gateway: gateway.into(),
        },
        _ => return None,
    };
    Some(ParsedTopic::Canonical(route))
}

pub fn topic(site: &str, gateway: &str, suffix: &str) -> String {
    format!("{TOPIC_PREFIX}/{site}/{gateway}/{suffix}")
}

pub fn telemetry_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "telemetry")
}
pub fn alert_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "alert")
}
pub fn status_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "status")
}
pub fn event_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "event")
}
pub fn config_ack_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "config/ack")
}
pub fn ota_progress_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "ota/progress")
}
pub fn cmd_config_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "cmd/config")
}
pub fn cmd_ota_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "cmd/ota")
}
pub fn cmd_reboot_topic(site: &str, gateway: &str) -> String {
    topic(site, gateway, "cmd/reboot")
}

/// Topics the backend subscribes to. Legacy topics are optional in the broker
/// (unused subscriptions are harmless).
pub fn backend_subscriptions() -> Vec<String> {
    let mut v = vec![
        format!("{TOPIC_PREFIX}/+/+/telemetry"),
        format!("{TOPIC_PREFIX}/+/+/alert"),
        format!("{TOPIC_PREFIX}/+/+/status"),
        format!("{TOPIC_PREFIX}/+/+/event"),
        format!("{TOPIC_PREFIX}/+/+/config/ack"),
        format!("{TOPIC_PREFIX}/+/+/ota/progress"),
        LEGACY_TELEMETRY_TOPIC.to_string(),
        LEGACY_ALERT_TOPIC.to_string(),
    ];
    v.sort();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_and_legacy_topics() {
        assert_eq!(
            parse_topic("pm/site-1/gw-1/telemetry"),
            Some(ParsedTopic::Canonical(TopicRoute::Telemetry {
                site: "site-1".into(),
                gateway: "gw-1".into()
            }))
        );
        assert_eq!(
            parse_topic("pm/site-1/gw-1/ota/progress"),
            Some(ParsedTopic::Canonical(TopicRoute::OtaProgress {
                site: "site-1".into(),
                gateway: "gw-1".into()
            }))
        );
        assert_eq!(
            parse_topic(LEGACY_TELEMETRY_TOPIC),
            Some(ParsedTopic::LegacyTelemetry)
        );
        assert_eq!(
            parse_topic(LEGACY_ALERT_TOPIC),
            Some(ParsedTopic::LegacyAlert)
        );
        assert_eq!(parse_topic("pm/site only/gw/telemetry"), None);
        assert_eq!(parse_topic("pm/site/gw/unknown"), None);
        assert_eq!(parse_topic("other/site/gw/telemetry"), None);
        assert_eq!(parse_topic("pm/site/gw/status/extra"), None);
    }

    #[test]
    fn builders_roundtrip() {
        assert_eq!(telemetry_topic("s", "g"), "pm/s/g/telemetry");
        assert_eq!(cmd_ota_topic("s", "g"), "pm/s/g/cmd/ota");
        assert!(backend_subscriptions().contains(&LEGACY_ALERT_TOPIC.to_string()));
        assert!(backend_subscriptions().contains(&"pm/+/+/ota/progress".to_string()));
    }
}
