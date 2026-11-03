use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};
use tcp_forwarder::config::{
    listener_addresses_conflict, validate_rules, AppConfig, ConfigStore, ForwardRule,
};

fn rule(id: &str, address: &str, port: u16) -> ForwardRule {
    ForwardRule {
        id: id.to_owned(),
        name: id.to_owned(),
        listen_address: address.to_owned(),
        listen_port: port,
        target_host: "127.0.0.1".to_owned(),
        target_port: 80,
        ..ForwardRule::default()
    }
}

fn temporary_directory(label: &str) -> std::path::PathBuf {
    let suffix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock should be after Unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "tcp-forwarder-{label}-{}-{suffix}",
        std::process::id()
    ))
}

#[test]
fn wildcard_ipv4_and_ipv6_listeners_are_conservatively_conflicting() {
    let ipv4 = "0.0.0.0:8080".parse::<SocketAddr>().unwrap();
    let ipv6 = "[::]:8080".parse::<SocketAddr>().unwrap();
    assert!(listener_addresses_conflict(ipv4, ipv6));
}

#[test]
fn specific_ipv4_and_ipv6_listeners_can_use_the_same_port() {
    let ipv4 = "127.0.0.1:8080".parse::<SocketAddr>().unwrap();
    let ipv6 = "[::1]:8080".parse::<SocketAddr>().unwrap();
    assert!(!listener_addresses_conflict(ipv4, ipv6));
}

#[test]
fn whitelist_matches_exact_ipv4_and_ipv6_addresses() {
    let mut value = rule("allowed", "0.0.0.0", 8080);
    value.allowed_clients = vec!["192.168.1.20".to_owned(), "2001:db8::20".to_owned()];
    assert!(value
        .allows_client("192.168.1.20".parse::<IpAddr>().unwrap())
        .unwrap());
    assert!(value
        .allows_client("2001:db8::20".parse::<IpAddr>().unwrap())
        .unwrap());
    assert!(!value
        .allows_client("2001:db8::21".parse::<IpAddr>().unwrap())
        .unwrap());
}

#[test]
fn config_round_trip_uses_json_file_and_version() {
    let directory = temporary_directory("round-trip");
    std::fs::create_dir_all(&directory).unwrap();
    let store = ConfigStore::new(directory.join("config.json"));
    let config = AppConfig {
        rules: vec![rule("one", "0.0.0.0", 18080)],
        ..AppConfig::default()
    };
    store.save(&config).unwrap();
    assert_eq!(store.load().unwrap(), config);
    let encoded = std::fs::read_to_string(store.path()).unwrap();
    assert!(encoded.contains("\"version\""));
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn old_config_without_close_to_tray_defaults_to_false() {
    let directory = temporary_directory("old-config");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("config.json");
    std::fs::write(&path, br#"{"version":1,"rules":[]}"#).unwrap();

    let config = ConfigStore::new(path).load().unwrap();

    assert!(!config.close_to_tray);
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn close_to_tray_round_trip_preserves_true_and_false() {
    let directory = temporary_directory("close-to-tray");
    std::fs::create_dir_all(&directory).unwrap();
    let store = ConfigStore::new(directory.join("config.json"));
    let true_config = AppConfig {
        close_to_tray: true,
        ..AppConfig::default()
    };
    store.save(&true_config).unwrap();
    assert!(store.load().unwrap().close_to_tray);

    let false_config = AppConfig::default();
    store.save(&false_config).unwrap();
    assert!(!store.load().unwrap().close_to_tray);

    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn invalid_rules_and_duplicate_ids_are_rejected_before_save() {
    let rules = vec![
        rule("one", "0.0.0.0", 18080),
        rule("two", "127.0.0.1", 18080),
    ];
    assert!(validate_rules(&rules).is_err());

    let duplicate_ids = vec![
        rule("same", "127.0.0.1", 18080),
        rule("same", "127.0.0.1", 18081),
    ];
    let error = validate_rules(&duplicate_ids).unwrap_err().to_string();
    assert!(error.contains("规则 ID 重复"));
}

#[test]
fn corrupt_json_is_reported_instead_of_replaced_by_defaults() {
    let directory = temporary_directory("corrupt");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("config.json");
    std::fs::write(&path, b"{not-json").unwrap();
    let error = ConfigStore::new(path).load().unwrap_err().to_string();
    assert!(error.contains("解析配置文件失败"));
    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn existing_directory_at_config_path_is_reported_as_read_error() {
    let directory = temporary_directory("directory");
    std::fs::create_dir_all(&directory).unwrap();
    let error = ConfigStore::new(&directory).load().unwrap_err().to_string();
    assert!(error.contains("读取配置文件失败"));
    let _ = std::fs::remove_dir_all(directory);
}
