use super::model::ManagerEvent;
use crate::config::ForwardRule;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch, OwnedSemaphorePermit};
use tokio::time::{timeout, Duration};

pub async fn proxy_connection(
    rule: ForwardRule,
    client: TcpStream,
    peer: SocketAddr,
    event_tx: mpsc::UnboundedSender<ManagerEvent>,
    mut stop_rx: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
) {
    let connect_result = tokio::select! {
        _ = wait_for_stop(&mut stop_rx) => {
            let _ = event_tx.send(ManagerEvent::Log {
                rule_id: Some(rule.id.clone()),
                level: "INFO".to_owned(),
                message: format!("规则停止，取消客户端 {peer} 的目标连接"),
            });
            return;
        }
        result = timeout(
            Duration::from_millis(rule.connect_timeout_ms),
            TcpStream::connect((rule.target_host.as_str(), rule.target_port)),
        ) => result,
    };

    let target = match connect_result {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            let _ = event_tx.send(ManagerEvent::Log {
                rule_id: Some(rule.id),
                level: "WARN".to_owned(),
                message: format!("目标连接失败（客户端 {peer}）：{error}"),
            });
            return;
        }
        Err(_) => {
            let _ = event_tx.send(ManagerEvent::Log {
                rule_id: Some(rule.id),
                level: "WARN".to_owned(),
                message: format!("目标连接超时（客户端 {peer}）"),
            });
            return;
        }
    };

    let _ = client.set_nodelay(true);
    let _ = target.set_nodelay(true);
    let rule_id = rule.id.clone();
    let _ = event_tx.send(ManagerEvent::ConnectionOpened {
        rule_id: rule_id.clone(),
    });
    let _ = event_tx.send(ManagerEvent::Log {
        rule_id: Some(rule_id.clone()),
        level: "INFO".to_owned(),
        message: format!(
            "客户端 {peer} 已连接目标 {}:{}",
            rule.target_host, rule.target_port
        ),
    });

    let bytes_to_target = Arc::new(AtomicU64::new(0));
    let bytes_to_client = Arc::new(AtomicU64::new(0));
    let (client_read, client_write) = client.into_split();
    let (target_read, target_write) = target.into_split();
    let forwarding = forward_streams(
        client_read,
        client_write,
        target_read,
        target_write,
        bytes_to_target.clone(),
        bytes_to_client.clone(),
    );
    tokio::pin!(forwarding);

    let mut traffic_interval = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(500),
        Duration::from_millis(500),
    );
    let mut reported_to_target = 0_u64;
    let mut reported_to_client = 0_u64;
    let close_reason = loop {
        tokio::select! {
            _ = wait_for_stop(&mut stop_rx) => break "规则停止".to_owned(),
            result = &mut forwarding => {
                if let Err(error) = result {
                    let _ = event_tx.send(ManagerEvent::Log {
                        rule_id: Some(rule_id.clone()),
                        level: "WARN".to_owned(),
                        message: format!("连接转发异常（客户端 {peer}）：{error}"),
                    });
                    break "转发异常".to_owned();
                }
                break "对端关闭".to_owned();
            }
            _ = traffic_interval.tick() => {
                emit_traffic_update(
                    &event_tx,
                    &rule_id,
                    &bytes_to_target,
                    &bytes_to_client,
                    &mut reported_to_target,
                    &mut reported_to_client,
                );
            }
        }
    };

    let totals = (
        bytes_to_target.load(Ordering::Relaxed),
        bytes_to_client.load(Ordering::Relaxed),
    );
    let remaining = (
        totals.0.saturating_sub(reported_to_target),
        totals.1.saturating_sub(reported_to_client),
    );
    let _ = event_tx.send(ManagerEvent::ConnectionClosed {
        rule_id: rule_id.clone(),
        bytes_to_target: remaining.0,
        bytes_to_client: remaining.1,
    });
    let _ = event_tx.send(ManagerEvent::Log {
        rule_id: Some(rule_id),
        level: "INFO".to_owned(),
        message: format!(
            "客户端 {peer} 连接已关闭（{close_reason}，上行 {} 字节，下行 {} 字节）",
            totals.0, totals.1
        ),
    });
}

async fn forward_streams<CR, CW, TR, TW>(
    client_read: CR,
    client_write: CW,
    target_read: TR,
    target_write: TW,
    bytes_to_target: Arc<AtomicU64>,
    bytes_to_client: Arc<AtomicU64>,
) -> io::Result<()>
where
    CR: AsyncRead + Unpin,
    CW: AsyncWrite + Unpin,
    TR: AsyncRead + Unpin,
    TW: AsyncWrite + Unpin,
{
    tokio::try_join!(
        copy_direction(client_read, target_write, bytes_to_target),
        copy_direction(target_read, client_write, bytes_to_client),
    )?;
    Ok(())
}

async fn copy_direction<R, W>(mut reader: R, mut writer: W, bytes: Arc<AtomicU64>) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            writer.shutdown().await?;
            return Ok(());
        }

        let mut written = 0;
        while written < read {
            let count = writer.write(&buffer[written..read]).await?;
            if count == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "目标连接写入了零字节",
                ));
            }
            written += count;
            bytes.fetch_add(count as u64, Ordering::Relaxed);
        }
    }
}

fn emit_traffic_update(
    event_tx: &mpsc::UnboundedSender<ManagerEvent>,
    rule_id: &str,
    bytes_to_target: &AtomicU64,
    bytes_to_client: &AtomicU64,
    reported_to_target: &mut u64,
    reported_to_client: &mut u64,
) {
    let totals = (
        bytes_to_target.load(Ordering::Relaxed),
        bytes_to_client.load(Ordering::Relaxed),
    );
    let delta = (
        totals.0.saturating_sub(*reported_to_target),
        totals.1.saturating_sub(*reported_to_client),
    );
    if delta.0 == 0 && delta.1 == 0 {
        return;
    }

    *reported_to_target = totals.0;
    *reported_to_client = totals.1;
    let _ = event_tx.send(ManagerEvent::TrafficUpdated {
        rule_id: rule_id.to_owned(),
        bytes_to_target: delta.0,
        bytes_to_client: delta.1,
    });
}

async fn wait_for_stop(stop_rx: &mut watch::Receiver<bool>) {
    while !*stop_rx.borrow() {
        if stop_rx.changed().await.is_err() {
            break;
        }
    }
}
