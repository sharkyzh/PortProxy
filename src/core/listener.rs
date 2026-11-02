use super::connection::proxy_connection;
use super::manager::InternalEvent;
use super::model::ManagerEvent;
use crate::config::ForwardRule;
use std::io::ErrorKind;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout, Duration};

pub async fn run_listener(
    rule: ForwardRule,
    listener: TcpListener,
    mut stop_rx: watch::Receiver<bool>,
    event_tx: mpsc::UnboundedSender<ManagerEvent>,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
    generation: u64,
) {
    let rule_id = rule.id.clone();
    let semaphore = Arc::new(Semaphore::new(rule.max_connections as usize));
    let mut connections = JoinSet::new();
    let mut failure = None;

    loop {
        tokio::select! {
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (client, peer) = match accepted {
                    Ok(connection) => connection,
                    Err(error) if matches!(
                        error.kind(),
                        ErrorKind::Interrupted
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::ConnectionReset
                    ) => continue,
                    Err(error) => {
                        failure = Some(format!("监听器接受连接失败: {error}"));
                        break;
                    }
                };

                if !is_allowed(&rule, peer, &event_tx) {
                    continue;
                }

                let permit = match semaphore.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        let _ = event_tx.send(ManagerEvent::Log {
                            rule_id: Some(rule_id.clone()),
                            level: "WARN".to_owned(),
                            message: format!("达到最大连接数 {}，拒绝客户端 {peer}", rule.max_connections),
                        });
                        continue;
                    }
                };

                let connection_rule = rule.clone();
                let connection_events = event_tx.clone();
                let connection_stop = stop_rx.clone();
                connections.spawn(async move {
                    proxy_connection(
                        connection_rule,
                        client,
                        peer,
                        connection_events,
                        connection_stop,
                        permit,
                    )
                    .await;
                });
            }
            joined = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = joined {
                    let _ = event_tx.send(ManagerEvent::Log {
                        rule_id: Some(rule_id.clone()),
                        level: "WARN".to_owned(),
                        message: format!("连接任务异常结束: {error}"),
                    });
                }
            }
        }
    }

    let drain = async { while connections.join_next().await.is_some() {} };
    if timeout(Duration::from_secs(2), drain).await.is_err() {
        connections.abort_all();
        while connections.join_next().await.is_some() {}
    }

    let _ = internal_tx.send(InternalEvent::Ended {
        id: rule_id,
        generation,
        error: failure,
    });
}

fn is_allowed(
    rule: &ForwardRule,
    peer: std::net::SocketAddr,
    event_tx: &mpsc::UnboundedSender<ManagerEvent>,
) -> bool {
    match rule.allows_client(peer.ip()) {
        Ok(true) => true,
        Ok(false) => {
            let _ = event_tx.send(ManagerEvent::Log {
                rule_id: Some(rule.id.clone()),
                level: "INFO".to_owned(),
                message: format!("客户端 {peer} 不在白名单中，连接已拒绝"),
            });
            false
        }
        Err(error) => {
            let _ = event_tx.send(ManagerEvent::Log {
                rule_id: Some(rule.id.clone()),
                level: "ERROR".to_owned(),
                message: error.to_string(),
            });
            false
        }
    }
}

#[allow(dead_code)]
fn _stream_type_marker(_: TcpStream) {}
