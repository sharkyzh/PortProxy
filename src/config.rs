use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("无法确定配置目录: {0}")]
    ExecutablePath(#[source] io::Error),
    #[error("读取配置文件失败: {0}")]
    Read(#[source] io::Error),
    #[error("解析配置文件失败: {0}")]
    Parse(#[source] serde_json::Error),
    #[error("写入配置文件失败: {0}")]
    Write(#[source] io::Error),
    #[error("配置校验失败: {0}")]
    Validation(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForwardRule {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    pub listen_address: String,
    pub listen_port: u16,
    pub target_host: String,
    pub target_port: u16,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    #[serde(default)]
    pub allowed_clients: Vec<String>,
}

impl Default for ForwardRule {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            enabled: false,
            listen_address: "0.0.0.0".to_owned(),
            listen_port: 0,
            target_host: String::new(),
            target_port: 0,
            max_connections: default_max_connections(),
            connect_timeout_ms: default_connect_timeout_ms(),
            allowed_clients: Vec::new(),
        }
    }
}

impl ForwardRule {
    pub fn listen_socket_addr(&self) -> Result<SocketAddr, ConfigError> {
        let address = self.listen_address.parse::<IpAddr>().map_err(|_| {
            ConfigError::Validation(format!("监听地址无效: {}", self.listen_address))
        })?;
        Ok(SocketAddr::new(address, self.listen_port))
    }

    pub fn allowed_client_addresses(&self) -> Result<Vec<IpAddr>, ConfigError> {
        self.allowed_clients
            .iter()
            .map(|value| {
                value
                    .trim()
                    .parse::<IpAddr>()
                    .map_err(|_| ConfigError::Validation(format!("客户端白名单地址无效: {value}")))
            })
            .collect()
    }

    pub fn allows_client(&self, client: IpAddr) -> Result<bool, ConfigError> {
        let allowed = self.allowed_client_addresses()?;
        Ok(allowed.is_empty() || allowed.contains(&client))
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.id.trim().is_empty() {
            return Err(ConfigError::Validation("规则 ID 不能为空".to_owned()));
        }
        let name = self.name.trim();
        if name.is_empty() {
            return Err(ConfigError::Validation("规则名称不能为空".to_owned()));
        }
        if name.chars().count() > 100 {
            return Err(ConfigError::Validation(
                "规则名称不能超过 100 个字符".to_owned(),
            ));
        }
        if self.listen_port == 0 {
            return Err(ConfigError::Validation(
                "入口端口必须在 1-65535 范围内".to_owned(),
            ));
        }
        if self.target_port == 0 {
            return Err(ConfigError::Validation(
                "服务端口必须在 1-65535 范围内".to_owned(),
            ));
        }
        self.listen_socket_addr()?;
        if self.target_host.trim().is_empty() {
            return Err(ConfigError::Validation("服务地址不能为空".to_owned()));
        }
        if self.target_host.contains('/')
            || self.target_host.contains(':') && self.target_host.parse::<IpAddr>().is_err()
        {
            return Err(ConfigError::Validation(
                "服务地址应填写主机名或 IP 地址，不要包含端口或路径".to_owned(),
            ));
        }
        if self.max_connections == 0 || self.max_connections > 100_000 {
            return Err(ConfigError::Validation(
                "最大连接数必须在 1-100000 范围内".to_owned(),
            ));
        }
        if self.connect_timeout_ms == 0 || self.connect_timeout_ms > 300_000 {
            return Err(ConfigError::Validation(
                "连接超时必须在 1-300000 毫秒范围内".to_owned(),
            ));
        }
        self.allowed_client_addresses()?;
        Ok(())
    }
}

fn default_max_connections() -> u32 {
    128
}

fn default_connect_timeout_ms() -> u64 {
    5_000
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub rules: Vec<ForwardRule>,
    #[serde(default)]
    pub close_to_tray: bool,
}

fn default_config_version() -> u32 {
    CONFIG_VERSION
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            rules: Vec::new(),
            close_to_tray: false,
        }
    }
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.version != CONFIG_VERSION {
            return Err(ConfigError::Validation(format!(
                "不支持的配置版本: {}",
                self.version
            )));
        }
        validate_rules(&self.rules)
    }
}

pub fn validate_rules(rules: &[ForwardRule]) -> Result<(), ConfigError> {
    let mut ids = HashSet::with_capacity(rules.len());
    for rule in rules {
        rule.validate()?;
        if !ids.insert(rule.id.as_str()) {
            return Err(ConfigError::Validation(format!(
                "规则 ID 重复: {}",
                rule.id
            )));
        }
    }

    for (index, left) in rules.iter().enumerate() {
        let left_addr = left.listen_socket_addr()?;
        for right in rules.iter().skip(index + 1) {
            let right_addr = right.listen_socket_addr()?;
            if listener_addresses_conflict(left_addr, right_addr) {
                return Err(ConfigError::Validation(format!(
                    "入口端口冲突: {}:{} 与 {}:{}",
                    left.listen_address, left.listen_port, right.listen_address, right.listen_port
                )));
            }
        }
    }
    Ok(())
}

pub fn listener_addresses_conflict(left: SocketAddr, right: SocketAddr) -> bool {
    if left.port() != right.port() {
        return false;
    }
    if left.is_ipv4() != right.is_ipv4() {
        // Windows may use a dual-stack IPv6 wildcard socket unless IPV6_V6ONLY is set.
        // Treat wildcard cross-family endpoints as conflicting to avoid a startup race.
        return left.ip().is_unspecified() || right.ip().is_unspecified();
    }
    let left_ip = left.ip();
    let right_ip = right.ip();
    left_ip == right_ip || left_ip.is_unspecified() || right_ip.is_unspecified()
}

#[derive(Clone, Debug)]
pub struct ConfigStore {
    path: PathBuf,
}

impl ConfigStore {
    pub fn beside_executable() -> Result<Self, ConfigError> {
        let executable = std::env::current_exe().map_err(ConfigError::ExecutablePath)?;
        let directory = executable
            .parent()
            .ok_or_else(|| ConfigError::Validation("可执行文件没有有效的父目录".to_owned()))?;
        Ok(Self::new(directory.join("config.json")))
    }

    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<AppConfig, ConfigError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(AppConfig::default());
            }
            Err(error) => return Err(ConfigError::Read(error)),
        };
        let config: AppConfig = serde_json::from_slice(&bytes).map_err(ConfigError::Parse)?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, config: &AppConfig) -> Result<(), ConfigError> {
        config.validate()?;
        let parent = self.path.parent().ok_or_else(|| {
            ConfigError::Write(io::Error::new(
                io::ErrorKind::InvalidInput,
                "配置文件没有父目录",
            ))
        })?;
        fs::create_dir_all(parent).map_err(ConfigError::Write)?;
        let temporary = self.path.with_extension("json.tmp");
        let result = (|| -> io::Result<()> {
            let encoded = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
            let mut file = fs::File::create(&temporary)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            replace_file(&temporary, &self.path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(ConfigError::Write)
    }
}

#[cfg(not(windows))]
fn replace_file(temporary: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(temporary, destination)
}

#[cfg(windows)]
fn replace_file(temporary: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let source: Vec<u16> = temporary.as_os_str().encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn wildcard_listener_conflicts_with_specific_listener() {
        let rules = vec![rule("a", "0.0.0.0", 8080), rule("b", "192.168.1.5", 8080)];
        assert!(validate_rules(&rules).is_err());
    }

    #[test]
    fn different_ports_do_not_conflict() {
        let rules = vec![rule("a", "0.0.0.0", 8080), rule("b", "0.0.0.0", 8081)];
        assert!(validate_rules(&rules).is_ok());
    }
}
