use tcp_forwarder::config::ForwardRule;
use tcp_forwarder::core::ManagerEvent;

#[test]
fn default_rule_uses_all_interfaces_and_safe_runtime_defaults() {
    let rule = ForwardRule::default();
    assert_eq!(rule.listen_address, "0.0.0.0");
    assert!(!rule.enabled);
    assert_eq!(rule.max_connections, 128);
    assert_eq!(rule.connect_timeout_ms, 5_000);
}

#[test]
fn manager_event_types_are_constructible_for_ui_bridge() {
    let event = ManagerEvent::ConnectionClosed {
        rule_id: "rule".to_owned(),
        bytes_to_target: 10,
        bytes_to_client: 20,
    };
    assert!(matches!(event, ManagerEvent::ConnectionClosed { .. }));
}
