//! Environment-based configuration, validated at startup.
//!
//! Every value has a local-safe default except `DATABASE_URL` and
//! `ISHTAR_AUTH_TOKEN`, which fail fast with the offending field name.

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

const DEFAULT_BIND_ADDR: &str = "127.0.0.1:3001";
const DEFAULT_PUBLIC_URL: &str = "http://127.0.0.1:3001";
const DEFAULT_ALLOWED_ORIGIN: &str = "http://localhost:5173";
const DEFAULT_DATA_DIR: &str = "./.dev/data";

/// Deployment environment. `prod` switches telemetry to JSON logs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Environment {
    Dev,
    Test,
    Prod,
}

impl Environment {
    pub fn as_str(self) -> &'static str {
        match self {
            Environment::Dev => "dev",
            Environment::Test => "test",
            Environment::Prod => "prod",
        }
    }
}

impl fmt::Display for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Environment {
    type Err = ConfigError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "dev" => Ok(Environment::Dev),
            "test" => Ok(Environment::Test),
            "prod" => Ok(Environment::Prod),
            other => Err(ConfigError::new(
                "ISHTAR_ENV",
                format!("must be one of dev, test, prod (got {other:?})"),
            )),
        }
    }
}

/// A configuration value that is missing or invalid. `field` names the
/// environment variable so the operator can fix it without a stack trace.
#[derive(Clone, Debug, thiserror::Error)]
#[error("{field}: {message}")]
pub struct ConfigError {
    pub field: String,
    pub message: String,
}

impl ConfigError {
    pub fn new(field: &str, message: impl Into<String>) -> Self {
        Self {
            field: field.to_owned(),
            message: message.into(),
        }
    }
}

/// Validated runtime configuration.
#[derive(Clone, Debug)]
pub struct Settings {
    pub env: Environment,
    pub bind_addr: SocketAddr,
    pub public_url: String,
    pub allowed_origin: String,
    pub database_url: String,
    pub auth_token: String,
    pub data_dir: PathBuf,
}

impl Settings {
    /// Read configuration from the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        let vars = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)));
        Self::from_iter(vars)
    }

    /// Build configuration from explicit key/value pairs. Unknown keys are
    /// ignored so the same parser can be fed a superset of variables.
    // The name is part of the FND-02 interface; it is not a `FromIterator` impl
    // because parsing can fail.
    #[allow(clippy::should_implement_trait)]
    pub fn from_iter<I: IntoIterator<Item = (String, String)>>(
        iter: I,
    ) -> Result<Self, ConfigError> {
        let mut vars = HashMap::new();
        for (key, value) in iter {
            vars.insert(key, value);
        }

        let env = match vars.get("ISHTAR_ENV") {
            Some(value) => value.parse()?,
            None => Environment::Dev,
        };

        let bind_addr = parse_addr("ISHTAR_BIND_ADDR", vars.get("ISHTAR_BIND_ADDR"))?;

        let allow_non_loopback = match vars.get("ISHTAR_ALLOW_NON_LOOPBACK") {
            Some(value) => parse_bool("ISHTAR_ALLOW_NON_LOOPBACK", value)?,
            None => false,
        };
        if !bind_addr.ip().is_loopback() && !allow_non_loopback {
            return Err(ConfigError::new(
                "ISHTAR_BIND_ADDR",
                format!(
                    "{} is not a loopback address; set ISHTAR_ALLOW_NON_LOOPBACK=true to accept the risk",
                    bind_addr
                ),
            ));
        }

        let database_url = required("DATABASE_URL", vars.get("DATABASE_URL"))?;
        let auth_token = required("ISHTAR_AUTH_TOKEN", vars.get("ISHTAR_AUTH_TOKEN"))?;

        Ok(Self {
            env,
            bind_addr,
            public_url: optional(
                "ISHTAR_PUBLIC_URL",
                vars.get("ISHTAR_PUBLIC_URL"),
                DEFAULT_PUBLIC_URL,
            )?,
            allowed_origin: optional(
                "ISHTAR_ALLOWED_ORIGIN",
                vars.get("ISHTAR_ALLOWED_ORIGIN"),
                DEFAULT_ALLOWED_ORIGIN,
            )?,
            database_url,
            auth_token,
            data_dir: PathBuf::from(optional(
                "ISHTAR_DATA_DIR",
                vars.get("ISHTAR_DATA_DIR"),
                DEFAULT_DATA_DIR,
            )?),
        })
    }
}

fn parse_addr(field: &str, value: Option<&String>) -> Result<SocketAddr, ConfigError> {
    match value {
        Some(value) => value.parse().map_err(|_| {
            ConfigError::new(field, format!("{value:?} is not a valid socket address"))
        }),
        None => DEFAULT_BIND_ADDR
            .parse()
            .map_err(|_| ConfigError::new(field, "default bind address is invalid")),
    }
}

fn parse_bool(field: &str, value: &str) -> Result<bool, ConfigError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(ConfigError::new(
            field,
            format!("must be true or false (got {other:?})"),
        )),
    }
}

fn required(field: &str, value: Option<&String>) -> Result<String, ConfigError> {
    match value {
        Some(value) if !value.trim().is_empty() => Ok(value.clone()),
        Some(_) => Err(ConfigError::new(field, "must not be empty")),
        None => Err(ConfigError::new(field, "is required")),
    }
}

fn optional(field: &str, value: Option<&String>, default: &str) -> Result<String, ConfigError> {
    match value {
        Some(value) if !value.trim().is_empty() => Ok(value.clone()),
        Some(_) => Err(ConfigError::new(field, "must not be empty")),
        None => Ok(default.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_database_url_is_rejected() {
        let err = Settings::from_iter([("ISHTAR_AUTH_TOKEN".into(), "t".into())]).unwrap_err();
        assert_eq!(err.field, "DATABASE_URL");
    }

    #[test]
    fn defaults_are_local_safe() {
        let s = Settings::from_iter([
            ("DATABASE_URL".into(), "postgres://x".into()),
            ("ISHTAR_AUTH_TOKEN".into(), "t".into()),
        ])
        .unwrap();
        assert_eq!(s.bind_addr.to_string(), "127.0.0.1:3001");
        assert_eq!(s.allowed_origin, "http://localhost:5173");
    }

    #[test]
    fn non_loopback_bind_requires_explicit_opt_in() {
        let err = Settings::from_iter([
            ("DATABASE_URL".into(), "postgres://x".into()),
            ("ISHTAR_AUTH_TOKEN".into(), "t".into()),
            ("ISHTAR_BIND_ADDR".into(), "0.0.0.0:3001".into()),
        ])
        .unwrap_err();
        assert_eq!(err.field, "ISHTAR_BIND_ADDR");
    }
}
