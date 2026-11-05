use std::time::Duration;
use tcp_forwarder::config::ForwardRule;
use tcp_forwarder::core::{spawn_manager, ManagerEvent, ManagerHandle, RuleStatus};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::UnboundedReceiver;

fn rule(id: &str, listen_port: u16, target_port: u16) -> ForwardRule {
    ForwardRule {
        id: id.to_owned(),
        name: id.to_owned(),
        listen_address: "127.0.0.1".to_owned(),
        listen_port,
        target_host: "127.0.0.1".to_owned(),
        target_port,
        ..ForwardRule::default()
    }
}

async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

async fn wait_for_running(events: &mut UnboundedReceiver<ManagerEvent>, id: &str) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(ManagerEvent::RuleStatus {
                    id: event_id,
                    status,
                    ..
                }) if event_id == id && matches!(status, RuleStatus::Running) => return,
                Some(_) => {}
                None => panic!("manager event channel closed before rule started"),
            }
        }
    })
    .await
    .expect("rule did not start in time");
}

async fn wait_for_log(
    events: &mut UnboundedReceiver<ManagerEvent>,
    id: &str,
    expected_message: &str,
) {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(ManagerEvent::Log {
                    rule_id: Some(event_id),
                    message,
                    ..
                }) if event_id == id && message.contains(expected_message) => return,
                Some(_) => {}
                None => panic!("manager event channel closed before expected log"),
            }
        }
    })
    .await
    .expect("expected manager log did not arrive in time");
}

async fn shutdown_manager(manager: ManagerHandle) {
    tokio::task::spawn_blocking(move || manager.shutdown())
        .await
        .expect("shutdown worker panicked")
        .expect("manager did not shut down cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn forwards_bytes_in_both_directions_and_reports_connection_lifecycle() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_address = target.local_addr().unwrap();
    let target_task = tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.unwrap();
        let mut input = [0_u8; 4];
        stream.read_exact(&mut input).await.unwrap();
        assert_eq!(&input, b"ping");
        stream.write_all(b"pong").await.unwrap();
    });

    let (manager, mut events) = spawn_manager();
    let listen_port = free_port().await;
    let rule = rule("forward", listen_port, target_address.port());
    manager.start_rule(rule).unwrap();
    wait_for_running(&mut events, "forward").await;

    let mut client = TcpStream::connect(("127.0.0.1", listen_port))
        .await
        .unwrap();
    client.write_all(b"ping").await.unwrap();
    let mut output = [0_u8; 4];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut output))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&output, b"pong");
    client.shutdown().await.unwrap();

    target_task.await.unwrap();
    shutdown_manager(manager).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn target_connection_failure_is_reported_without_stopping_listener() {
    let target_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_probe.local_addr().unwrap().port();
    drop(target_probe);

    let (manager, mut events) = spawn_manager();
    let listen_port = free_port().await;
    let mut failure_rule = rule("failure", listen_port, target_port);
    failure_rule.connect_timeout_ms = 100;
    manager.start_rule(failure_rule).unwrap();
    wait_for_running(&mut events, "failure").await;

    let _client = TcpStream::connect(("127.0.0.1", listen_port))
        .await
        .unwrap();
    wait_for_log(&mut events, "failure", "目标连接").await;
    shutdown_manager(manager).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn maximum_connection_limit_rejects_additional_clients() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    let (manager, mut events) = spawn_manager();
    let listen_port = free_port().await;
    let mut limited_rule = rule("limited", listen_port, target_port);
    limited_rule.max_connections = 1;
    manager.start_rule(limited_rule).unwrap();
    wait_for_running(&mut events, "limited").await;

    let first_client = TcpStream::connect(("127.0.0.1", listen_port))
        .await
        .unwrap();
    let (first_target, _) = tokio::time::timeout(Duration::from_secs(2), target.accept())
        .await
        .unwrap()
        .unwrap();
    let _second_client = TcpStream::connect(("127.0.0.1", listen_port))
        .await
        .unwrap();
    wait_for_log(&mut events, "limited", "达到最大连接数").await;

    drop(first_client);
    drop(first_target);
    shutdown_manager(manager).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiple_rules_can_stop_independently() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target.local_addr().unwrap().port();
    let first_port = free_port().await;
    let second_port = free_port().await;
    let first_rule = rule("first", first_port, target_port);
    let second_rule = rule("second", second_port, target_port);
    let (manager, mut events) = spawn_manager();
    manager.start_all(vec![first_rule, second_rule]).unwrap();
    wait_for_running(&mut events, "first").await;
    wait_for_running(&mut events, "second").await;

    assert!(manager.stop_rule_and_wait("first").unwrap());
    let second_client = TcpStream::connect(("127.0.0.1", second_port))
        .await
        .unwrap();
    let (_target_stream, _) = tokio::time::timeout(Duration::from_secs(2), target.accept())
        .await
        .unwrap()
        .unwrap();
    drop(second_client);
    shutdown_manager(manager).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_stop_stops_running_rules_and_ignores_unknown_ids() {
    let target_probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_probe.local_addr().unwrap().port();
    drop(target_probe);

    let first_port = free_port().await;
    let second_port = free_port().await;
    let (manager, mut events) = spawn_manager();
    manager
        .start_all(vec![
            rule("first", first_port, target_port),
            rule("second", second_port, target_port),
        ])
        .unwrap();
    wait_for_running(&mut events, "first").await;
    wait_for_running(&mut events, "second").await;

    let stop_manager = manager.clone();
    let mut stopped = tokio::task::spawn_blocking(move || {
        stop_manager.stop_rules_and_wait(vec![
            "first".to_owned(),
            "second".to_owned(),
            "missing".to_owned(),
        ])
    })
    .await
    .expect("stop worker panicked")
    .expect("batch stop failed");
    stopped.sort();
    assert_eq!(stopped, vec!["first".to_owned(), "second".to_owned()]);

    assert!(TcpStream::connect(("127.0.0.1", first_port)).await.is_err());
    assert!(TcpStream::connect(("127.0.0.1", second_port))
        .await
        .is_err());

    shutdown_manager(manager).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn active_connection_reports_batched_traffic_without_duplicate_close_totals() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_address = target.local_addr().unwrap();
    let (release_target_tx, release_target_rx) = tokio::sync::oneshot::channel();
    let target_task = tokio::spawn(async move {
        let (mut stream, _) = target.accept().await.unwrap();
        let mut input = [0_u8; 4];
        stream.read_exact(&mut input).await.unwrap();
        assert_eq!(&input, b"ping");
        stream.write_all(b"pong").await.unwrap();
        let _ = release_target_rx.await;
    });

    let (manager, mut events) = spawn_manager();
    let listen_port = free_port().await;
    manager
        .start_rule(rule("traffic", listen_port, target_address.port()))
        .unwrap();
    wait_for_running(&mut events, "traffic").await;

    let mut client = TcpStream::connect(("127.0.0.1", listen_port))
        .await
        .unwrap();
    client.write_all(b"ping").await.unwrap();
    let mut output = [0_u8; 4];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut output))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&output, b"pong");

    let first_batch = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Some(ManagerEvent::TrafficUpdated {
                    rule_id,
                    bytes_to_target,
                    bytes_to_client,
                }) if rule_id == "traffic" && (bytes_to_target > 0 || bytes_to_client > 0) => {
                    break (bytes_to_target, bytes_to_client);
                }
                Some(_) => {}
                None => panic!("manager event channel closed before traffic update"),
            }
        }
    })
    .await
    .expect("traffic update did not arrive in time");
    assert!(first_batch.0 > 0 || first_batch.1 > 0);

    client.shutdown().await.unwrap();
    let _ = release_target_tx.send(());
    target_task.await.unwrap();

    let close_totals = tokio::time::timeout(Duration::from_secs(2), async {
        let mut batched = first_batch;
        loop {
            match events.recv().await {
                Some(ManagerEvent::TrafficUpdated {
                    rule_id,
                    bytes_to_target,
                    bytes_to_client,
                }) if rule_id == "traffic" => {
                    batched.0 += bytes_to_target;
                    batched.1 += bytes_to_client;
                }
                Some(ManagerEvent::ConnectionClosed {
                    rule_id,
                    bytes_to_target,
                    bytes_to_client,
                }) if rule_id == "traffic" => {
                    break (batched.0 + bytes_to_target, batched.1 + bytes_to_client);
                }
                Some(_) => {}
                None => panic!("manager event channel closed before connection close"),
            }
        }
    })
    .await
    .expect("connection close did not arrive in time");
    assert_eq!(close_totals, (4, 4));

    shutdown_manager(manager).await;
}
