use super::listener::run_listener;
use super::model::{ManagerCommand, ManagerEvent, RuleStatus};
use crate::config::ForwardRule;
use std::collections::{HashMap, HashSet};
use std::thread;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::runtime::Builder;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

#[derive(Debug)]
pub(crate) enum InternalEvent {
    Ended {
        id: String,
        generation: u64,
        error: Option<String>,
    },
}

struct RunningRule {
    stop_tx: watch::Sender<bool>,
    join: JoinHandle<()>,
    generation: u64,
}

#[derive(Clone)]
pub struct ManagerHandle {
    command_tx: mpsc::UnboundedSender<ManagerCommand>,
}

impl ManagerHandle {
    pub fn start_rule(&self, rule: ForwardRule) -> Result<(), String> {
        self.command_tx
            .send(ManagerCommand::StartRule(rule))
            .map_err(|_| "网络管理线程已退出".to_owned())
    }

    pub fn stop_rule(&self, id: impl Into<String>) -> Result<(), String> {
        self.command_tx
            .send(ManagerCommand::StopRule {
                id: id.into(),
                completion: None,
            })
            .map_err(|_| "网络管理线程已退出".to_owned())
    }

    pub fn stop_rule_and_wait(&self, id: impl Into<String>) -> Result<bool, String> {
        let (completion_tx, completion_rx) = std::sync::mpsc::channel();
        self.command_tx
            .send(ManagerCommand::StopRule {
                id: id.into(),
                completion: Some(completion_tx),
            })
            .map_err(|_| "网络管理线程已退出".to_owned())?;
        completion_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "停止规则未在超时内完成".to_owned())
    }

    pub fn stop_rules_and_wait(&self, ids: Vec<String>) -> Result<Vec<String>, String> {
        let (completion_tx, completion_rx) = std::sync::mpsc::channel();
        self.command_tx
            .send(ManagerCommand::StopRules {
                ids,
                completion: Some(completion_tx),
            })
            .map_err(|_| "网络管理线程已退出".to_owned())?;
        completion_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "停止规则未在超时内完成".to_owned())
    }

    pub fn start_all(&self, rules: Vec<ForwardRule>) -> Result<(), String> {
        self.command_tx
            .send(ManagerCommand::StartAll(rules))
            .map_err(|_| "网络管理线程已退出".to_owned())
    }

    pub fn stop_all(&self) -> Result<(), String> {
        self.command_tx
            .send(ManagerCommand::StopAll)
            .map_err(|_| "网络管理线程已退出".to_owned())
    }

    pub fn shutdown(&self) -> Result<(), String> {
        let (completion_tx, completion_rx) = std::sync::mpsc::channel();
        self.command_tx
            .send(ManagerCommand::Shutdown(completion_tx))
            .map_err(|_| "网络管理线程已退出".to_owned())?;
        completion_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "网络管理线程未在超时内退出".to_owned())
    }
}

pub fn spawn_manager() -> (ManagerHandle, mpsc::UnboundedReceiver<ManagerEvent>) {
    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();

    thread::Builder::new()
        .name("tcp-forwarder-network".to_owned())
        .spawn(move || {
            let runtime = Builder::new_multi_thread()
                .enable_io()
                .enable_time()
                .build()
                .expect("failed to create Tokio runtime");
            runtime.block_on(ForwarderManager::new(command_rx, event_tx).run());
        })
        .expect("failed to spawn network manager thread");

    (ManagerHandle { command_tx }, event_rx)
}

struct ForwarderManager {
    command_rx: mpsc::UnboundedReceiver<ManagerCommand>,
    event_tx: mpsc::UnboundedSender<ManagerEvent>,
    internal_tx: mpsc::UnboundedSender<InternalEvent>,
    internal_rx: mpsc::UnboundedReceiver<InternalEvent>,
    running: HashMap<String, RunningRule>,
    next_generation: u64,
}

impl ForwarderManager {
    fn new(
        command_rx: mpsc::UnboundedReceiver<ManagerCommand>,
        event_tx: mpsc::UnboundedSender<ManagerEvent>,
    ) -> Self {
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        Self {
            command_rx,
            event_tx,
            internal_tx,
            internal_rx,
            running: HashMap::new(),
            next_generation: 0,
        }
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                command = self.command_rx.recv() => {
                    match command {
                        Some(ManagerCommand::StartRule(rule)) => self.start_rule(rule).await,
                        Some(ManagerCommand::StopRule { id, completion }) => {
                            let stopped = self.stop_rule(&id).await;
                            if let Some(completion) = completion {
                                let _ = completion.send(stopped);
                            }
                        }
                        Some(ManagerCommand::StopRules { ids, completion }) => {
                            let stopped = self.stop_rules(ids).await;
                            if let Some(completion) = completion {
                                let _ = completion.send(stopped);
                            }
                        }
                        Some(ManagerCommand::StartAll(rules)) => {
                            for rule in rules {
                                self.start_rule(rule).await;
                            }
                        }
                        Some(ManagerCommand::StopAll) => self.stop_all().await,
                        Some(ManagerCommand::Shutdown(completion)) => {
                            self.stop_all().await;
                            let _ = completion.send(());
                            break;
                        }
                        None => {
                            self.stop_all().await;
                            break;
                        }
                    }
                }
                internal = self.internal_rx.recv() => {
                    if let Some(event) = internal {
                        self.handle_internal(event);
                    }
                }
            }
        }
    }

    async fn start_rule(&mut self, rule: ForwardRule) {
        if self.running.contains_key(&rule.id) {
            self.emit_log(Some(rule.id), "INFO", "规则已经在运行");
            return;
        }

        let id = rule.id.clone();
        let _ = self.event_tx.send(ManagerEvent::RuleStatus {
            id: id.clone(),
            status: RuleStatus::Starting,
            message: None,
        });
        if let Err(error) = rule.validate() {
            self.fail_rule(id, error.to_string());
            return;
        }
        let address = match rule.listen_socket_addr() {
            Ok(address) => address,
            Err(error) => {
                self.fail_rule(id, error.to_string());
                return;
            }
        };
        let listener = match TcpListener::bind(address).await {
            Ok(listener) => listener,
            Err(error) => {
                self.fail_rule(id, format!("无法监听 {address}: {error}"));
                return;
            }
        };

        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        let (stop_tx, stop_rx) = watch::channel(false);
        let event_tx = self.event_tx.clone();
        let internal_tx = self.internal_tx.clone();
        let task_rule = rule.clone();
        let join = tokio::spawn(async move {
            run_listener(
                task_rule,
                listener,
                stop_rx,
                event_tx,
                internal_tx,
                generation,
            )
            .await;
        });
        self.running.insert(
            id.clone(),
            RunningRule {
                stop_tx,
                join,
                generation,
            },
        );
        let _ = self.event_tx.send(ManagerEvent::RuleStatus {
            id: id.clone(),
            status: RuleStatus::Running,
            message: None,
        });
        self.emit_log(Some(id), "INFO", &format!("已监听 {address}"));
    }

    fn begin_stop(&mut self, id: &str) -> Option<(String, JoinHandle<()>)> {
        let running = self.running.remove(id)?;
        let _ = self.event_tx.send(ManagerEvent::RuleStatus {
            id: id.to_owned(),
            status: RuleStatus::Stopping,
            message: None,
        });
        let _ = running.stop_tx.send(true);
        Some((id.to_owned(), running.join))
    }

    async fn stop_rule(&mut self, id: &str) -> bool {
        let Some((id, join)) = self.begin_stop(id) else {
            return false;
        };
        let _ = join.await;
        let _ = self.event_tx.send(ManagerEvent::RuleStatus {
            id: id.clone(),
            status: RuleStatus::Stopped,
            message: None,
        });
        self.emit_log(Some(id), "INFO", "规则已停止");
        true
    }

    async fn stop_rules(&mut self, ids: Vec<String>) -> Vec<String> {
        let unique: HashSet<String> = ids.into_iter().collect();
        let joins = unique
            .iter()
            .filter_map(|id| self.begin_stop(id))
            .collect::<Vec<_>>();
        let mut stopped = Vec::with_capacity(joins.len());
        for (id, join) in joins {
            let _ = join.await;
            let _ = self.event_tx.send(ManagerEvent::RuleStatus {
                id: id.clone(),
                status: RuleStatus::Stopped,
                message: None,
            });
            self.emit_log(Some(id.clone()), "INFO", "规则已停止");
            stopped.push(id);
        }
        stopped
    }

    async fn stop_all(&mut self) {
        let ids: Vec<String> = self.running.keys().cloned().collect();
        let joins = ids
            .iter()
            .filter_map(|id| self.begin_stop(id))
            .collect::<Vec<_>>();
        for (id, join) in joins {
            let _ = join.await;
            let _ = self.event_tx.send(ManagerEvent::RuleStatus {
                id: id.clone(),
                status: RuleStatus::Stopped,
                message: None,
            });
            self.emit_log(Some(id), "INFO", "规则已停止");
        }
    }

    fn handle_internal(&mut self, event: InternalEvent) {
        match event {
            InternalEvent::Ended {
                id,
                generation,
                error,
            } => {
                let is_current = self
                    .running
                    .get(&id)
                    .map(|running| running.generation == generation)
                    .unwrap_or(false);
                if !is_current {
                    return;
                }
                self.running.remove(&id);
                match error {
                    Some(error) => self.fail_rule(id, error),
                    None => {
                        let _ = self.event_tx.send(ManagerEvent::RuleStatus {
                            id,
                            status: RuleStatus::Stopped,
                            message: None,
                        });
                    }
                }
            }
        }
    }

    fn fail_rule(&self, id: String, message: String) {
        let _ = self.event_tx.send(ManagerEvent::RuleStatus {
            id: id.clone(),
            status: RuleStatus::Error,
            message: Some(message.clone()),
        });
        self.emit_log(Some(id), "ERROR", &message);
    }

    fn emit_log(&self, rule_id: Option<String>, level: &str, message: &str) {
        let _ = self.event_tx.send(ManagerEvent::Log {
            rule_id,
            level: level.to_owned(),
            message: message.to_owned(),
        });
    }
}
