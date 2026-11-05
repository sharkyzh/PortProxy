use crate::config::ForwardRule;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleStatus {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

impl RuleStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stopped => "已停止",
            Self::Starting => "启动中",
            Self::Running => "运行中",
            Self::Stopping => "停止中",
            Self::Error => "启动失败",
        }
    }
}

#[derive(Clone, Debug)]
pub enum ManagerCommand {
    StartRule(ForwardRule),
    StopRule {
        id: String,
        completion: Option<std::sync::mpsc::Sender<bool>>,
    },
    StopRules {
        ids: Vec<String>,
        completion: Option<std::sync::mpsc::Sender<Vec<String>>>,
    },
    StartAll(Vec<ForwardRule>),
    StopAll,
    Shutdown(std::sync::mpsc::Sender<()>),
}

#[derive(Clone, Debug)]
pub enum ManagerEvent {
    RuleStatus {
        id: String,
        status: RuleStatus,
        message: Option<String>,
    },
    ConnectionOpened {
        rule_id: String,
    },
    TrafficUpdated {
        rule_id: String,
        bytes_to_target: u64,
        bytes_to_client: u64,
    },
    ConnectionClosed {
        rule_id: String,
        bytes_to_target: u64,
        bytes_to_client: u64,
    },
    Log {
        rule_id: Option<String>,
        level: String,
        message: String,
    },
}
