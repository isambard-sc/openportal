// SPDX-FileCopyrightText: © 2024 Christopher Woods <Christopher.Woods@bristol.ac.uk>
// SPDX-License-Identifier: MIT

use anyhow::{Context, Result};
use bradshaw::Utc;
use greatwestern::grammar;
use greatwestern::storagereport;
use greatwestern::usagereport;
use greatwestern::usageunit;
use once_cell::sync::Lazy;
use paddington::SecretKey;
use pyo3::basic::CompareOp;
use pyo3::exceptions::{PyOSError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDate, PyDateTime, PyFloat, PyInt, PyList, PyString, PyTzInfo};
use pyo3::{IntoPyObject, PyResult, Python};
#[cfg(feature = "generate-stubs")]
use pyo3_stub_gen::derive::*;
#[cfg(feature = "generate-stubs")]
use pyo3_stub_gen::{define_stub_info_gatherer, PyStubType, TypeInfo};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::HashMap;
use std::path;
use std::sync::RwLock;
use templemeads::destination;
use templemeads::diagnostics as mod_diagnostics;
use templemeads::health as mod_health;
use templemeads::job;
use templemeads::notification as mod_notification;
use templemeads::portal_identifier;
use templemeads::server::{sign_api_call, SignatureVersion, SIGNATURE_VERSION_HEADER};
use templemeads::Error;
use url::Url;

mod errors;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    url: Url,
    key: SecretKey,
}

///
/// Load the client configuration from the passed filename.
///
fn local_load_config(config_file: &path::PathBuf) -> Result<(), Error> {
    // see if this config_file exists - return an error if it doesn't
    let config_file = path::absolute(config_file)?;

    // read the config file
    let config = std::fs::read_to_string(&config_file)
        .with_context(|| format!("Could not read config file: {:?}", config_file))?;

    // parse the config file
    let config: BridgeConfig = toml::from_str(&config)
        .with_context(|| format!("Could not parse config file fron toml: {:?}", config_file))?;

    let mut singleton_config = match SINGLETON_CONFIG.write() {
        Ok(guard) => guard,
        Err(e) => {
            return Err(Error::Locked(format!(
                "Could not get a lock on the config. Error: {:?}",
                e
            )))
        }
    };

    // update the singleton config
    *singleton_config = Some(config);

    Ok(())
}

///
/// Return the current global config object - this will return an error
/// if the config has not been loaded.
///
fn get_config() -> Result<BridgeConfig, Error> {
    let locked_config = match SINGLETON_CONFIG.read() {
        Ok(locked_config) => locked_config,
        Err(e) => {
            return Err(Error::Locked(format!(
                "Could not get a lock on the config. Error: {:?}",
                e
            )))
        }
    };

    let config = match locked_config.as_ref() {
        Some(config) => config,
        None => {
            return Err(Error::InvalidConfig(
                "Config has not been loaded. Please call load_config() first.".to_owned(),
            ))
        }
    };

    Ok(config.clone())
}

// We use the singleton pattern for the BridgeConfig, as we only need to set
// this once, and it will be used by all functions
static SINGLETON_CONFIG: Lazy<RwLock<Option<BridgeConfig>>> = Lazy::new(|| RwLock::new(None));

fn call_get<T>(function: &str) -> Result<T, Error>
where
    T: DeserializeOwned,
{
    tracing::debug!("Calling get /{}", function);

    let config = get_config()?;

    // Retry logic with exponential backoff for rate limiting
    const MAX_RETRIES: u32 = 5;
    const INITIAL_BACKOFF_MS: u64 = 100;

    for attempt in 0..=MAX_RETRIES {
        let date = Utc::now();
        let url = config.url.join(function).context("Could not join URL")?;

        // Generate a unique nonce for replay attack prevention
        let nonce = uuid::Uuid::new_v4().to_string();
        // GET requests have no body, so sign with empty slice
        let auth_token = sign_api_call(&config.key, &date, "get", function, &[], Some(&nonce))?;

        // The aws-lc-rs TLS provider, which offers a post-quantum key exchange -
        // reqwest is built without a provider of its own, so this must come
        // first. `Client::new()` would panic, and so abort Python, on failure.
        paddington::install_crypto_provider().context("Could not set up TLS")?;
        let result = reqwest::blocking::Client::builder()
            .build()
            .context("Could not build an HTTP client")?
            .get(url)
            .query(&[("openportal-version", "0.1")])
            .header("Accept", "application/json")
            .header("Authorization", auth_token)
            .header("Date", date.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
            .header("X-Nonce", nonce)
            // `sign_api_call` signs the V2 canonical string, so the server must be
            // told to verify that form rather than the legacy V1 one. See
            // docs/specifications/security-review-2.md (finding R29).
            .header(
                SIGNATURE_VERSION_HEADER,
                SignatureVersion::V2.as_header_value(),
            )
            .send()
            .with_context(|| format!("Could not call function: {}", function))?;

        tracing::debug!("Response: {:?}", result);

        if result.status().is_success() {
            return Ok(result.json::<T>().context("Could not decode from json")?);
        } else if result.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < MAX_RETRIES
        {
            // Rate limited - backoff and retry
            let backoff_ms = INITIAL_BACKOFF_MS * 2_u64.pow(attempt);
            tracing::warn!(
                "Rate limited on attempt {} for function: {}. Backing off for {}ms",
                attempt + 1,
                function,
                backoff_ms
            );
            std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
        } else {
            return Err(Error::Call(format!(
                "Could not get response for function: {}. Status: {}. Response: {:?}",
                function,
                result.status(),
                result
            )));
        }
    }

    // If we exhausted all retries
    Err(Error::Call(format!(
        "Exceeded maximum retries ({}) for function: {} due to rate limiting",
        MAX_RETRIES, function
    )))
}

fn call_post<T>(function: &str, arguments: serde_json::Value) -> Result<T, Error>
where
    T: DeserializeOwned,
{
    tracing::debug!("Calling post /{} with arguments: {:?}", function, arguments);

    let config = get_config()?;

    // Retry logic with exponential backoff for rate limiting
    const MAX_RETRIES: u32 = 5;
    const INITIAL_BACKOFF_MS: u64 = 100;

    // Serialize the arguments once to get the exact bytes we'll send
    let body_bytes =
        serde_json::to_vec(&arguments).with_context(|| "Could not serialize arguments to JSON")?;

    for attempt in 0..=MAX_RETRIES {
        let date = Utc::now();
        let url = config.url.join(function).context("Could not join URL")?;

        // Generate a unique nonce for replay attack prevention
        let nonce = uuid::Uuid::new_v4().to_string();
        // Sign the exact bytes we're about to send
        let auth_token = sign_api_call(
            &config.key,
            &date,
            "post",
            function,
            &body_bytes,
            Some(&nonce),
        )?;

        // The aws-lc-rs TLS provider, which offers a post-quantum key exchange -
        // reqwest is built without a provider of its own, so this must come
        // first. `Client::new()` would panic, and so abort Python, on failure.
        paddington::install_crypto_provider().context("Could not set up TLS")?;
        let result = reqwest::blocking::Client::builder()
            .build()
            .context("Could not build an HTTP client")?
            .post(url)
            .query(&[("openportal-version", "0.1")])
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("Authorization", auth_token)
            .header("Date", date.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
            .header("X-Nonce", nonce)
            .header(
                SIGNATURE_VERSION_HEADER,
                SignatureVersion::V2.as_header_value(),
            )
            .body(body_bytes.clone())
            .send()
            .with_context(|| format!("Could not call function: {}", function))?;

        tracing::debug!("Response: {:?}", result);

        if result.status().is_success() {
            return Ok(result.json::<T>().context("Could not decode from json")?);
        } else if result.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && attempt < MAX_RETRIES
        {
            // Rate limited - backoff and retry
            let backoff_ms = INITIAL_BACKOFF_MS * 2_u64.pow(attempt);
            tracing::warn!(
                "Rate limited on attempt {} for function: {}. Backing off for {}ms",
                attempt + 1,
                function,
                backoff_ms
            );
            std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
        } else {
            return Err(Error::Call(format!(
                "Could not get response for function: {}. Status: {}. Response: {:?}",
                function,
                result.status(),
                result
            )));
        }
    }

    // If we exhausted all retries
    Err(Error::Call(format!(
        "Exceeded maximum retries ({}) for function: {} due to rate limiting",
        MAX_RETRIES, function
    )))
}

///
/// Load the OpenPortal configuration from the passed file
/// and set it as the global configuration.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn load_config(config_file: path::PathBuf) -> PyResult<()> {
    match local_load_config(&config_file) {
        Ok(_) => Ok(()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Return whether or not a valid configuration has been loaded
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn is_config_loaded() -> PyResult<bool> {
    match SINGLETON_CONFIG.read() {
        Ok(guard) => Ok(guard.is_some()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Initialize log tracing for the OpenPortal client. This will print
/// logs to stdout.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn initialize_tracing() -> PyResult<()> {
    // Initialize tracing
    templemeads::config::initialise_tracing();
    Ok(())
}

///
/// The FailedJobEntry object for diagnostics reports
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedJobEntry(mod_diagnostics::FailedJobEntry);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl FailedJobEntry {
    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    #[getter]
    fn destination(&self) -> PyResult<String> {
        Ok(self.0.destination.clone())
    }

    #[getter]
    fn instruction(&self) -> PyResult<String> {
        Ok(self.0.instruction.clone())
    }

    #[getter]
    fn error_message(&self) -> PyResult<String> {
        Ok(self.0.error_message.clone())
    }

    #[getter]
    fn count(&self) -> PyResult<usize> {
        Ok(self.0.count)
    }

    #[getter]
    fn first_seen<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.first_seen.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn last_seen<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.last_seen.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    fn __copy__(&self) -> PyResult<FailedJobEntry> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<FailedJobEntry> {
        Ok(self.clone())
    }
}

impl From<mod_diagnostics::FailedJobEntry> for FailedJobEntry {
    fn from(diagnostics_report: mod_diagnostics::FailedJobEntry) -> Self {
        FailedJobEntry(diagnostics_report)
    }
}

///
/// The SlowJobEntry object for diagnostics reports
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlowJobEntry(mod_diagnostics::SlowJobEntry);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl SlowJobEntry {
    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    #[getter]
    fn destination(&self) -> PyResult<String> {
        Ok(self.0.destination.clone())
    }

    #[getter]
    fn instruction(&self) -> PyResult<String> {
        Ok(self.0.instruction.clone())
    }

    #[getter]
    fn duration_ms(&self) -> PyResult<f64> {
        Ok(self.0.duration_ms)
    }

    #[getter]
    fn completed_at<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.completed_at.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    fn __copy__(&self) -> PyResult<SlowJobEntry> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<SlowJobEntry> {
        Ok(self.clone())
    }
}

impl From<mod_diagnostics::SlowJobEntry> for SlowJobEntry {
    fn from(diagnostics_report: mod_diagnostics::SlowJobEntry) -> Self {
        SlowJobEntry(diagnostics_report)
    }
}

///
/// The ExpiredJobEntry object for diagnostics reports
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpiredJobEntry(mod_diagnostics::ExpiredJobEntry);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl ExpiredJobEntry {
    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    #[getter]
    fn destination(&self) -> PyResult<String> {
        Ok(self.0.destination.clone())
    }

    #[getter]
    fn instruction(&self) -> PyResult<String> {
        Ok(self.0.instruction.clone())
    }

    #[getter]
    fn created_at<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.created_at.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn expired_at<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.expired_at.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn count(&self) -> PyResult<usize> {
        Ok(self.0.count)
    }

    fn __copy__(&self) -> PyResult<ExpiredJobEntry> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<ExpiredJobEntry> {
        Ok(self.clone())
    }
}

impl From<mod_diagnostics::ExpiredJobEntry> for ExpiredJobEntry {
    fn from(diagnostics_report: mod_diagnostics::ExpiredJobEntry) -> Self {
        ExpiredJobEntry(diagnostics_report)
    }
}

///
/// The RunningJobEntry object for diagnostics reports
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningJobEntry(mod_diagnostics::RunningJobEntry);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl RunningJobEntry {
    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    #[getter]
    fn destination(&self) -> PyResult<String> {
        Ok(self.0.destination.clone())
    }

    #[getter]
    fn instruction(&self) -> PyResult<String> {
        Ok(self.0.instruction.clone())
    }

    #[getter]
    fn started_at<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.started_at.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn count(&self) -> PyResult<usize> {
        Ok(self.0.count)
    }

    #[getter]
    fn running_for_seconds(&self) -> PyResult<i64> {
        Ok(self.0.running_for_seconds)
    }

    fn __copy__(&self) -> PyResult<RunningJobEntry> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<RunningJobEntry> {
        Ok(self.clone())
    }
}

impl From<mod_diagnostics::RunningJobEntry> for RunningJobEntry {
    fn from(diagnostics_report: mod_diagnostics::RunningJobEntry) -> Self {
        RunningJobEntry(diagnostics_report)
    }
}

/// A single log entry captured from the tracing framework
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry(mod_diagnostics::LogEntry);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl LogEntry {
    #[getter]
    fn timestamp<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.timestamp.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn level(&self) -> PyResult<String> {
        Ok(self.0.level.clone())
    }

    #[getter]
    fn target(&self) -> PyResult<String> {
        Ok(self.0.target.clone())
    }

    #[getter]
    fn message(&self) -> PyResult<String> {
        Ok(self.0.message.clone())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(format!("{}", self.0))
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<LogEntry> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<LogEntry> {
        Ok(self.clone())
    }
}

impl From<mod_diagnostics::LogEntry> for LogEntry {
    fn from(entry: mod_diagnostics::LogEntry) -> Self {
        LogEntry(entry)
    }
}

///
/// Notification send/receive/failure totals for a single agent
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationStatistics(mod_diagnostics::NotificationStatistics);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl NotificationStatistics {
    #[getter]
    fn total_received(&self) -> PyResult<usize> {
        Ok(self.0.total_received)
    }

    #[getter]
    fn total_sent(&self) -> PyResult<usize> {
        Ok(self.0.total_sent)
    }

    #[getter]
    fn total_failed(&self) -> PyResult<usize> {
        Ok(self.0.total_failed)
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(format!(
            "NotificationStatistics(received={}, sent={}, failed={})",
            self.0.total_received, self.0.total_sent, self.0.total_failed
        ))
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<NotificationStatistics> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<NotificationStatistics> {
        Ok(self.clone())
    }
}

impl From<mod_diagnostics::NotificationStatistics> for NotificationStatistics {
    fn from(s: mod_diagnostics::NotificationStatistics) -> Self {
        NotificationStatistics(s)
    }
}

/// The DiagnosticsReport object returned from diagnostics requests
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiagnosticsReport(mod_diagnostics::DiagnosticsReport);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl DiagnosticsReport {
    #[getter]
    fn agent_name(&self) -> PyResult<String> {
        Ok(self.0.agent_name.clone())
    }

    #[getter]
    fn generated_at<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.generated_at.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn failed_jobs(&self) -> PyResult<Vec<FailedJobEntry>> {
        Ok(self.0.failed_jobs.iter().cloned().map(Into::into).collect())
    }

    #[getter]
    fn slowest_jobs(&self) -> PyResult<Vec<SlowJobEntry>> {
        Ok(self
            .0
            .slowest_jobs
            .iter()
            .cloned()
            .map(Into::into)
            .collect())
    }

    #[getter]
    fn expired_jobs(&self) -> PyResult<Vec<ExpiredJobEntry>> {
        Ok(self
            .0
            .expired_jobs
            .iter()
            .cloned()
            .map(Into::into)
            .collect())
    }

    #[getter]
    fn running_jobs(&self) -> PyResult<Vec<RunningJobEntry>> {
        Ok(self
            .0
            .running_jobs
            .iter()
            .cloned()
            .map(Into::into)
            .collect())
    }

    #[getter]
    fn warnings(&self) -> PyResult<Vec<String>> {
        Ok(self.0.warnings.clone())
    }

    #[getter]
    fn notification_statistics(&self) -> PyResult<NotificationStatistics> {
        Ok(self.0.notification_statistics.clone().into())
    }

    /// Return log entries in chronological order (oldest first).
    /// `max=0` returns all. `level` filters by level ("INFO", "WARN+", etc.).
    /// `search` does a case-insensitive substring match on the message.
    #[pyo3(signature = (max=0, level=None, search=None))]
    fn logs(
        &self,
        max: usize,
        level: Option<String>,
        search: Option<String>,
    ) -> PyResult<Vec<LogEntry>> {
        Ok(self
            .0
            .logs(max, level.as_deref(), search.as_deref())
            .into_iter()
            .map(Into::into)
            .collect())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_pretty_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<DiagnosticsReport> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<DiagnosticsReport> {
        Ok(self.clone())
    }
}

impl From<mod_diagnostics::DiagnosticsReport> for DiagnosticsReport {
    fn from(diagnostics_report: mod_diagnostics::DiagnosticsReport) -> Self {
        DiagnosticsReport(diagnostics_report)
    }
}

///
/// Return type for the diagnostics function
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostics {
    pub status: String,
    #[serde(default)]
    #[serde(rename = "report")]
    pub diagnostics: Option<DiagnosticsReport>,
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Diagnostics {
    #[getter]
    fn status(&self) -> PyResult<String> {
        Ok(self.status.clone())
    }

    #[getter]
    fn detail(&self) -> PyResult<Option<DiagnosticsReport>> {
        Ok(self.diagnostics.clone())
    }

    fn __str__(&self) -> PyResult<String> {
        let mut s = format!("Diagnostics( status: {}", self.status);
        if let Some(ref diagnostics) = self.diagnostics {
            s.push_str(&format!(
                ", detail:\n{}\n",
                diagnostics.0.to_pretty_string()
            ));
        }
        s.push_str(" )");
        Ok(s)
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Diagnostics> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Diagnostics> {
        Ok(self.clone())
    }

    fn is_healthy(&self) -> PyResult<bool> {
        Ok(self.status == "ok")
    }

    /// Return log entries from the contained report in chronological order (oldest first).
    /// `max=0` returns all. `level` filters by level ("INFO", "WARN+", etc.).
    /// `search` does a case-insensitive substring match on the message.
    #[pyo3(signature = (max=0, level=None, search=None))]
    fn logs(
        &self,
        max: usize,
        level: Option<String>,
        search: Option<String>,
    ) -> PyResult<Vec<LogEntry>> {
        match &self.diagnostics {
            Some(report) => Ok(report
                .0
                .logs(max, level.as_deref(), search.as_deref())
                .into_iter()
                .map(Into::into)
                .collect()),
            None => Ok(Vec::new()),
        }
    }
}

///
/// Fetch the diagnostics report from an agent in the OpenPortal system.
///
/// Parameters:
/// - destination: Dot-separated path to the agent (e.g., "brics.aip2.clusters")
///                Empty string means get the diagnostics from the bridge itself.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn diagnostics(destination: &str) -> PyResult<Diagnostics> {
    tracing::debug!("Calling /diagnostics with destination={}", destination);

    let params = serde_json::json!({
        "destination": destination,
    });

    match call_post::<Diagnostics>("diagnostics", params) {
        Ok(response) => Ok(response),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// The HealthInfo object for each of the agent health checks
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthInfo(mod_health::HealthInfo);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl HealthInfo {
    #[getter]
    fn name(&self) -> PyResult<String> {
        Ok(self.0.name.clone())
    }

    #[getter]
    fn agent_type(&self) -> PyResult<String> {
        Ok(self.0.agent_type.to_string())
    }

    #[getter]
    fn connected(&self) -> PyResult<bool> {
        Ok(self.0.connected)
    }

    #[getter]
    fn active_jobs(&self) -> PyResult<u64> {
        Ok(self.0.active_jobs as u64)
    }

    #[getter]
    fn pending_jobs(&self) -> PyResult<u64> {
        Ok(self.0.pending_jobs as u64)
    }

    #[getter]
    fn running_jobs(&self) -> PyResult<u64> {
        Ok(self.0.running_jobs as u64)
    }

    #[getter]
    fn completed_jobs(&self) -> PyResult<u64> {
        Ok(self.0.completed_jobs as u64)
    }

    #[getter]
    fn successful_jobs(&self) -> PyResult<u64> {
        Ok(self.0.successful_jobs as u64)
    }

    #[getter]
    fn expired_jobs(&self) -> PyResult<u64> {
        Ok(self.0.expired_jobs as u64)
    }

    #[getter]
    fn errored_jobs(&self) -> PyResult<u64> {
        Ok(self.0.errored_jobs as u64)
    }

    #[getter]
    fn duplicate_jobs(&self) -> PyResult<u64> {
        Ok(self.0.duplicate_jobs as u64)
    }

    #[getter]
    fn inflight_jobs(&self) -> PyResult<u64> {
        Ok(self.0.inflight_jobs as u64)
    }

    #[getter]
    fn queued_jobs(&self) -> PyResult<u64> {
        Ok(self.0.queued_jobs as u64)
    }

    #[getter]
    fn worker_count(&self) -> PyResult<u64> {
        Ok(self.0.worker_count as u64)
    }

    #[getter]
    fn memory_bytes(&self) -> PyResult<u64> {
        Ok(self.0.memory_bytes)
    }

    #[getter]
    fn cpu_percent(&self) -> PyResult<f32> {
        Ok(self.0.cpu_percent)
    }

    #[getter]
    fn system_memory_total(&self) -> PyResult<u64> {
        Ok(self.0.system_memory_total)
    }

    #[getter]
    fn system_cpus(&self) -> PyResult<u32> {
        Ok(self.0.system_cpus as u32)
    }

    #[getter]
    fn job_time_min_ms(&self) -> PyResult<f64> {
        Ok(self.0.job_time_min_ms)
    }

    #[getter]
    fn job_time_max_ms(&self) -> PyResult<f64> {
        Ok(self.0.job_time_max_ms)
    }

    #[getter]
    fn job_time_mean_ms(&self) -> PyResult<f64> {
        Ok(self.0.job_time_mean_ms)
    }

    #[getter]
    fn job_time_median_ms(&self) -> PyResult<f64> {
        Ok(self.0.job_time_median_ms)
    }

    #[getter]
    fn job_time_count(&self) -> PyResult<u32> {
        Ok(self.0.job_time_count as u32)
    }

    #[getter]
    fn total_completed(&self) -> PyResult<u64> {
        Ok(self.0.total_completed as u64)
    }

    #[getter]
    fn total_failed(&self) -> PyResult<u64> {
        Ok(self.0.total_failed as u64)
    }

    #[getter]
    fn total_expired(&self) -> PyResult<u64> {
        Ok(self.0.total_expired as u64)
    }

    #[getter]
    fn total_slow(&self) -> PyResult<u64> {
        Ok(self.0.total_slow as u64)
    }

    #[getter]
    fn start_time<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.start_time.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn current_time<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.current_time.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn uptime_seconds(&self) -> PyResult<u64> {
        Ok(self.0.uptime_seconds as u64)
    }

    #[getter]
    fn engine(&self) -> PyResult<String> {
        Ok(self.0.engine.clone())
    }

    #[getter]
    fn version(&self) -> PyResult<String> {
        Ok(self.0.version.clone())
    }

    #[getter]
    fn last_updated<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.last_updated.timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn x(&self) -> PyResult<HealthInfo> {
        // return a copy that has any children removed. This
        // allows just the health of this single agent to be
        // extracted (x) and printed
        let mut clone = self.clone();
        clone.0.peers.clear();
        Ok(clone)
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_pretty_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<HealthInfo> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<HealthInfo> {
        Ok(self.clone())
    }

    fn keys(&self) -> PyResult<Vec<String>> {
        Ok(self.0.peers.keys().cloned().collect())
    }

    fn __getitem__(&self, key: &str) -> PyResult<HealthInfo> {
        match self.0.peers.get(key) {
            Some(peer_health) => Ok((**peer_health).clone().into()),
            None => Err(PyErr::new::<PyOSError, _>(format!(
                "No peer health info for key: {}",
                key
            ))),
        }
    }

    fn peers(&self) -> PyResult<HashMap<String, HealthInfo>> {
        let mut result: HashMap<String, HealthInfo> = HashMap::new();
        for (key, value) in &self.0.peers {
            result.insert(key.clone(), (**value).clone().into());
        }
        Ok(result)
    }
}

impl From<mod_health::HealthInfo> for HealthInfo {
    fn from(health_info: mod_health::HealthInfo) -> Self {
        HealthInfo(health_info)
    }
}

///
/// Return type for the health function
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    pub status: String,
    #[serde(default)]
    pub health: Option<HealthInfo>,
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Health {
    #[getter]
    fn status(&self) -> PyResult<String> {
        Ok(self.status.clone())
    }

    #[getter]
    fn detail(&self) -> PyResult<Option<HealthInfo>> {
        Ok(self.health.clone())
    }

    fn __str__(&self) -> PyResult<String> {
        let mut s = format!("Health( status: {}", self.status);
        if let Some(ref health) = self.health {
            s.push_str(&format!(", detail:\n{}\n", health.0.to_pretty_string()));
        }
        s.push_str(" )");
        Ok(s)
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Health> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Health> {
        Ok(self.clone())
    }

    fn is_healthy(&self) -> PyResult<bool> {
        Ok(self.status == "ok")
    }

    fn __getitem__(&self, key: &str) -> PyResult<HealthInfo> {
        match &self.health {
            Some(health_info) => match health_info.0.name == key {
                true => Ok(health_info.clone()),
                false => Err(PyErr::new::<PyOSError, _>(format!(
                    "No health information available for key: {}",
                    key
                ))),
            },
            None => Err(PyErr::new::<PyOSError, _>(
                "No health information available",
            )),
        }
    }

    fn keys(&self) -> PyResult<Vec<String>> {
        match &self.health {
            Some(health_info) => Ok(vec![health_info.0.name.clone()]),
            None => Ok(vec![]),
        }
    }
}

///
/// Return the health of the OpenPortal system.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn health() -> PyResult<Health> {
    tracing::debug!("Calling /health");
    match call_get::<Health>("health") {
        Ok(response) => Ok(response),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Return type for the restart function
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestartResponse {
    pub status: String,
    pub message: String,
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl RestartResponse {
    #[getter]
    fn status(&self) -> PyResult<String> {
        Ok(self.status.clone())
    }

    #[getter]
    fn message(&self) -> PyResult<String> {
        Ok(self.message.clone())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(format!(
            "RestartResponse( status: {}, message: {} )",
            self.status, self.message
        ))
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<RestartResponse> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<RestartResponse> {
        Ok(self.clone())
    }

    fn is_ok(&self) -> PyResult<bool> {
        Ok(self.status == "ok")
    }
}

///
/// Restart an agent in the OpenPortal system.
///
/// Parameters:
/// - restart_type: Type of restart ("soft", "hard", etc.)
/// - destination: Dot-separated path to the agent (e.g., "brics.aip2.clusters")
///                Empty string means restart the bridge itself
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn restart(restart_type: &str, destination: &str) -> PyResult<RestartResponse> {
    tracing::debug!(
        "Calling /restart with type={}, destination={}",
        restart_type,
        destination
    );

    let params = serde_json::json!({
        "restart_type": restart_type,
        "destination": destination,
    });

    match call_post::<RestartResponse>("restart", params) {
        Ok(response) => Ok(response),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Return type for the run function. This represents the job being
/// run, and provides functions that let you query the status and
/// get the results
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job(job::Job<greatwestern::Hpc>);

impl Job {
    /// This job's failure as a Python exception.
    ///
    /// Prefers the structured `JobError` the failing agent attached, and falls
    /// back to reading the message only when the job came from a peer that
    /// predates it. Not a `#[pymethods]` entry - it returns a `PyErr`, which is
    /// how a failure is raised, not a value Python is handed.
    fn typed_error(&self) -> PyErr {
        match self.0.error() {
            Some(error) => errors::to_pyerr_from_kind(error),
            None => errors::to_pyerr(&self.0.error_message().unwrap_or_default()),
        }
    }
}

impl From<job::Job<greatwestern::Hpc>> for Job {
    fn from(job: job::Job<greatwestern::Hpc>) -> Self {
        Job(job)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Job {
    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Job> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Job> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Job, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn to_json(&self) -> PyResult<String> {
        self.0
            .to_json()
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    #[staticmethod]
    fn from_json(json: &str) -> PyResult<Self> {
        match job::Job::<greatwestern::Hpc>::from_json(json) {
            Ok(job) => Ok(job.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[getter]
    fn id(&self) -> PyResult<Uuid> {
        Ok(self.0.id().into())
    }

    #[getter]
    fn destination(&self) -> PyResult<Destination> {
        Ok(self.0.destination().into())
    }

    #[getter]
    fn forwarded_for(&self) -> PyResult<Option<Destination>> {
        Ok(self.0.forwarded_for().map(|d| d.into()))
    }

    #[getter]
    fn instruction(&self) -> PyResult<Instruction> {
        Ok(self.0.instruction().into())
    }

    #[getter]
    fn is_expired(&self) -> PyResult<bool> {
        Ok(self.0.is_expired())
    }

    #[getter]
    fn is_finished(&self) -> PyResult<bool> {
        Ok(self.0.is_finished())
    }

    #[getter]
    fn is_duplicate(&self) -> PyResult<bool> {
        Ok(self.0.is_duplicate())
    }

    #[getter]
    fn state(&self) -> PyResult<Status> {
        Ok(self.0.state().into())
    }

    #[getter]
    fn created<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.created().timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn changed<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.changed().timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn version(&self) -> PyResult<u64> {
        Ok(self.0.version())
    }

    #[getter]
    fn is_error(&self) -> bool {
        self.0.is_error()
    }

    #[getter]
    fn error_message(&self) -> PyResult<String> {
        match self.0.error_message() {
            Some(message) => Ok(message.clone()),
            None => Ok("".to_string()),
        }
    }

    #[getter]
    fn progress_message(&self) -> PyResult<String> {
        match self.0.progress_message() {
            Some(message) => Ok(message.clone()),
            None => Ok("".to_string()),
        }
    }

    fn update(&mut self) -> PyResult<()> {
        // don't update if the job is already finished
        if self.is_finished()? {
            return Ok(());
        }

        match status(self.clone()) {
            Ok(updated) => {
                *self = updated;
                Ok(())
            }
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[pyo3(signature = (max_ms=1000))]
    fn wait(&mut self, max_ms: i64) -> PyResult<bool> {
        if max_ms < 0 {
            // wait forever...
            while !self.is_finished()? {
                // sleep for 100ms
                std::thread::sleep(std::time::Duration::from_millis(100));
                self.update()?;
            }
        } else {
            let max_ms: u64 = max_ms as u64;

            let mut total_waited: u64 = 0;

            // check at least 10 times, with a minimum of 1ms and a maximum of 100ms
            let delta: u64 = (max_ms / 10).clamp(1, 100);

            while !self.is_finished()? && total_waited < max_ms {
                // sleep for 100ms
                std::thread::sleep(std::time::Duration::from_millis(delta));
                self.update()?;
                total_waited += delta;
            }
        }

        self.is_finished()
    }

    fn completed_none(&self) -> PyResult<Job> {
        match self.0.completed_none() {
            Ok(result) => Ok(result.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn completed(&self, py: Python<'_>, result: Py<PyAny>) -> PyResult<Job> {
        macro_rules! try_extract {
            ($type:ty, $transform:expr) => {
                if let Ok(val) = result.extract::<$type>(py) {
                    let inner_result = $transform(val);
                    return match self.0.completed(inner_result) {
                        Ok(result) => Ok(result.into()),
                        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                    };
                }
            };
        }

        // Single value extractions
        try_extract!(bool, |v| v);
        try_extract!(String, |v| v);
        try_extract!(UserIdentifier, |v: UserIdentifier| v.0.clone());
        try_extract!(ProjectIdentifier, |v: ProjectIdentifier| v.0.clone());
        try_extract!(PortalIdentifier, |v: PortalIdentifier| v.0.clone());
        try_extract!(UserMapping, |v: UserMapping| v.0.clone());
        try_extract!(ProjectMapping, |v: ProjectMapping| v.0.clone());
        try_extract!(UsageReport, |v: UsageReport| v.0.clone());
        try_extract!(ProjectUsageReport, |v: ProjectUsageReport| v.0.clone());
        try_extract!(ProjectStorageReport, |v: ProjectStorageReport| v.0.clone());
        try_extract!(StorageReport, |v: StorageReport| v.0.clone());
        try_extract!(Usage, |v: Usage| v.0);
        try_extract!(DateRange, |v: DateRange| v.0.clone());
        try_extract!(ProjectTemplate, |v: ProjectTemplate| v.0.clone());
        try_extract!(AwardDetails, |v: AwardDetails| v.0.clone());
        try_extract!(StorageSize, |v: StorageSize| v.0);
        try_extract!(StorageUsage, |v: StorageUsage| v.0);
        try_extract!(QuotaLimit, |v: QuotaLimit| v.0.clone());
        try_extract!(Quota, |v: Quota| v.0.clone());
        try_extract!(Volume, |v: Volume| v.0.clone());

        try_extract!(Vec<UserIdentifier>, |v: Vec<UserIdentifier>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        try_extract!(Vec<ProjectIdentifier>, |v: Vec<ProjectIdentifier>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        try_extract!(Vec<PortalIdentifier>, |v: Vec<PortalIdentifier>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        try_extract!(Vec<ProjectMapping>, |v: Vec<ProjectMapping>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        try_extract!(Vec<UserMapping>, |v: Vec<UserMapping>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        // `get_awards` answers a list of these, and without this arm it could
        // not answer at all: no other `Vec<T>` extraction matches a list of
        // `AwardDetails`, so a non-empty answer fell through to "Could not
        // extract result type". Named `Vec<ProjectDetails>` on the wire, via
        // `NamedType for AwardDetails` - see the matching arm in `result`,
        // which is the half that makes it readable.
        try_extract!(Vec<AwardDetails>, |v: Vec<AwardDetails>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        try_extract!(Vec<String>, |v| v);
        try_extract!(Vec<Usage>, |v: Vec<Usage>| {
            v.into_iter().map(|item| item.0).collect::<Vec<_>>()
        });
        try_extract!(Vec<StorageSize>, |v: Vec<StorageSize>| {
            v.into_iter().map(|item| item.0).collect::<Vec<_>>()
        });
        try_extract!(Vec<StorageUsage>, |v: Vec<StorageUsage>| {
            v.into_iter().map(|item| item.0).collect::<Vec<_>>()
        });
        try_extract!(Vec<QuotaLimit>, |v: Vec<QuotaLimit>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        try_extract!(Vec<Quota>, |v: Vec<Quota>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });
        try_extract!(Vec<Volume>, |v: Vec<Volume>| {
            v.into_iter().map(|item| item.0.clone()).collect::<Vec<_>>()
        });

        // HashMap types - need to extract from PyDict and manually convert
        if let Ok(dict) = result.bind(py).cast::<pyo3::types::PyDict>() {
            let mut map: std::collections::HashMap<
                greatwestern::storage::Volume,
                greatwestern::storage::Quota,
            > = std::collections::HashMap::new();
            let mut is_volume_quota_dict = true;

            for (key, value) in dict.iter() {
                if let (Ok(k), Ok(v)) = (key.extract::<Volume>(), value.extract::<Quota>()) {
                    map.insert(k.0.clone(), v.0.clone());
                } else {
                    is_volume_quota_dict = false;
                    break;
                }
            }

            // Deliberately no `!map.is_empty()` here. An empty dict is a
            // legitimate answer - "this project has no quotas set" - and
            // refusing it made that unsayable: `completed({})` failed with
            // "Could not extract result type", which is a hard failure rather
            // than a mislabel. Nor is it ambiguous the way an empty list is:
            // this is the only dict type in the table, so `{}` has exactly one
            // reading. An empty *list* is ambiguous between every `Vec<T>` and
            // gets whichever arm is tried first, but that is harmless - the
            // reader turns `[]` into an empty list under any of those names.
            if is_volume_quota_dict {
                return match self.0.completed(map) {
                    Ok(result) => Ok(result.into()),
                    Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };
            }
        }

        Err(PyErr::new::<PyOSError, _>("Could not extract result type"))
    }

    /// Mark this job as failed.
    ///
    /// `error` is either a plain string, or an exception instance - typically
    /// one of the classes in `openportal` (`ManagedProjectPendingError`,
    /// `ManagedProjectRejectedError`, ...). An exception is encoded as
    /// `"<ClassName>: <message>"` so the awarding portal can recover which
    /// class it was; see `docs/specifications/site-portal-api.md` §3.3.
    fn errored(&self, error: &Bound<'_, PyAny>) -> PyResult<Job> {
        let message = if error.is_instance_of::<pyo3::exceptions::PyBaseException>() {
            errors::from_exception(error)?
        } else {
            error.extract::<String>()?
        };

        let result = match self.0.errored(&message) {
            Ok(result) => result,
            Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        };

        Ok(result.into())
    }

    /// The typed error this job failed with, or `None` if it did not fail.
    ///
    /// The class is recovered from the error message, so a failure raised as
    /// `ManagedProjectPendingError` on the far side of the network arrives
    /// back as one here. An unrecognised message becomes
    /// `OpenPortalOtherError` with its text intact.
    #[getter]
    fn error(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if !self.0.is_error() {
            return Ok(py.None());
        }

        Ok(self.typed_error().into_value(py).into_any())
    }

    /// The machine-readable kind of this job's failure, or `""` if it did not
    /// fail.
    ///
    /// A stable discriminant such as `"award_pending"` or `"expired"`. This is
    /// the field to branch on when the exception classes are not granular
    /// enough - notably for a kind contributed by a domain this module has no
    /// class for. Reconstructed from the message when the failure came from a
    /// peer that predates structured errors.
    #[getter]
    fn error_kind(&self) -> PyResult<String> {
        Ok(self
            .0
            .error_or_infer()
            .map(|e| e.kind().to_owned())
            .unwrap_or_default())
    }

    /// The name of the type this job's result is, or `"None"` if it has none.
    ///
    /// The counterpart to [`result`]: that gives the value, this gives the name
    /// it travelled under. Most Python never needs it - `result` has already
    /// used it to decide what to build - but it is the only way to see what a
    /// job was *answered as*, which matters in two places.
    ///
    /// Answering an instruction with the wrong type is not a failure either
    /// side detects: a well-formed value under the wrong name deserialises
    /// into the wrong thing or not at all, and nothing on the wire objects. A
    /// portal's own tests are where that gets caught, and they need to be able
    /// to look.
    ///
    /// It is also how an unrecognised type is diagnosed. `result` raises
    /// `Unknown result type: X` for a name this module cannot build, and X is
    /// the useful half of that - a peer answering with a type newer than this
    /// module is a version mismatch rather than a fault, and this says so.
    ///
    /// Note the names are the *Rust* type names, so they are not always the
    /// Python class: an `AwardDetails` is `"ProjectDetails"`, and a list is
    /// `"Vec<T>"` of the element's name. Unlike a `Job` on either the Rust or
    /// the Java side, an unfinished job answers `"None"` here rather than
    /// nothing at all, matching `error_kind`'s empty string.
    #[getter]
    fn result_type(&self) -> PyResult<String> {
        match self.0.result_type() {
            Ok(result_type) => Ok(result_type),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    /// Raise this job's error, if it has one. A no-op otherwise.
    fn raise_for_error(&self) -> PyResult<()> {
        if self.0.is_error() {
            return Err(self.typed_error());
        }

        Ok(())
    }

    #[getter]
    fn result<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if !self.is_finished()? {
            return Err(PyErr::new::<PyOSError, _>("Job is not finished"));
        }

        if self.0.is_error() {
            // Typed rather than a bare OSError, and compatible with it:
            // every class in the hierarchy derives from OSError.
            return Err(self.typed_error());
        }

        let result_type = match self.0.result_type() {
            Ok(result_type) => result_type,
            Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        };

        match result_type.as_str() {
            "String" => {
                let result = match self.0.result::<String>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(PyString::new(py, &result).into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "bool" => {
                let result = match self.0.result::<bool>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    // A Python `bool`, not the integer it used to be cast to:
                    // `0 == False`, but `0 is False` does not hold, and an
                    // answer like `is_feature_supported` is naturally tested
                    // with `is`.
                    Some(result) => Ok(pyo3::types::PyBool::new(py, result).to_owned().into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "None" => Ok(py.None().into_bound(py)),
            "UserIdentifier" => {
                let result = match self.0.result::<grammar::UserIdentifier>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(UserIdentifier::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "ProjectIdentifier" => {
                let result = match self.0.result::<grammar::ProjectIdentifier>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(ProjectIdentifier::from(result)
                        .into_pyobject(py)?
                        .into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "PortalIdentifier" => {
                let result = match self.0.result::<portal_identifier::PortalIdentifier>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        Ok(PortalIdentifier::from(result).into_pyobject(py)?.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "UserMapping" => {
                let result = match self.0.result::<grammar::UserMapping>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(UserMapping::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "ProjectMapping" => {
                let result = match self.0.result::<grammar::ProjectMapping>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(ProjectMapping::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "UsageReport" => {
                let result = match self.0.result::<usagereport::UsageReport>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(UsageReport::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "ProjectUsageReport" => {
                let result = match self.0.result::<usagereport::ProjectUsageReport>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(ProjectUsageReport::from(result)
                        .into_pyobject(py)?
                        .into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "ProjectStorageReport" => {
                let result = match self.0.result::<storagereport::ProjectStorageReport>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(ProjectStorageReport::from(result)
                        .into_pyobject(py)?
                        .into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "StorageReport" => {
                let result = match self.0.result::<storagereport::StorageReport>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(StorageReport::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Usage" => {
                let result = match self.0.result::<usagereport::Usage>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(Usage::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "DateRange" => {
                let result = match self.0.result::<grammar::DateRange>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(DateRange::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "ProjectDetails" => {
                let result = match self.0.result::<grammar::ProjectDetails>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(AwardDetails::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "ProjectTemplate" => {
                let result = match self.0.result::<grammar::ProjectTemplate>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(ProjectTemplate::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<String>" => {
                let result = match self.0.result::<Vec<String>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(PyString::new(py, &item))?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<UserIdentifier>" => {
                let result = match self.0.result::<Vec<grammar::UserIdentifier>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(UserIdentifier::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<UserMapping>" => {
                let result = match self.0.result::<Vec<grammar::UserMapping>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(UserMapping::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<ProjectIdentifier>" => {
                let result = match self.0.result::<Vec<grammar::ProjectIdentifier>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(ProjectIdentifier::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<ProjectMapping>" => {
                let result = match self.0.result::<Vec<grammar::ProjectMapping>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(ProjectMapping::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<ProjectDetails>" => {
                let result = match self.0.result::<Vec<grammar::AwardDetails>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(AwardDetails::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<PortalIdentifier>" => {
                let result = match self.0.result::<Vec<portal_identifier::PortalIdentifier>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(PortalIdentifier::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "StorageSize" => {
                let result = match self.0.result::<greatwestern::storage::StorageSize>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(StorageSize::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "StorageUsage" => {
                let result = match self.0.result::<greatwestern::storage::StorageUsage>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(StorageUsage::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "QuotaLimit" => {
                let result = match self.0.result::<greatwestern::storage::QuotaLimit>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(QuotaLimit::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Quota" => {
                let result = match self.0.result::<greatwestern::storage::Quota>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(Quota::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Volume" => {
                let result = match self.0.result::<greatwestern::storage::Volume>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => Ok(Volume::from(result).into_pyobject(py)?.into_any()),
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<StorageSize>" => {
                let result = match self.0.result::<Vec<greatwestern::storage::StorageSize>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(StorageSize::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<StorageUsage>" => {
                let result = match self.0.result::<Vec<greatwestern::storage::StorageUsage>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(StorageUsage::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<QuotaLimit>" => {
                let result = match self.0.result::<Vec<greatwestern::storage::QuotaLimit>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(QuotaLimit::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<Quota>" => {
                let result = match self.0.result::<Vec<greatwestern::storage::Quota>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(Quota::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "Vec<Volume>" => {
                let result = match self.0.result::<Vec<greatwestern::storage::Volume>>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let list = PyList::empty(py);
                        for item in result {
                            list.append(Volume::from(item).into_pyobject(py)?)?;
                        }
                        Ok(list.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            "HashMap<Volume, Quota>" => {
                let result = match self.0.result::<std::collections::HashMap<
                    greatwestern::storage::Volume,
                    greatwestern::storage::Quota,
                >>() {
                    Ok(result) => result,
                    Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                };

                match result {
                    Some(result) => {
                        let dict = pyo3::types::PyDict::new(py);
                        for (key, value) in result {
                            dict.set_item(
                                Volume::from(key).into_pyobject(py)?,
                                Quota::from(value).into_pyobject(py)?,
                            )?;
                        }
                        Ok(dict.into_any())
                    }
                    None => Ok(py.None().into_bound(py)),
                }
            }
            _ => Err(PyErr::new::<PyOSError, _>(format!(
                "Unknown result type: {}",
                result_type
            ))),
        }
    }
}

///
/// Wrappers for the publicly exposed data types
///

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DateRange(grammar::DateRange);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl DateRange {
    #[new]
    fn new(start_date: bradshaw::NaiveDate, end_date: bradshaw::NaiveDate) -> PyResult<Self> {
        Ok(grammar::DateRange::from_chrono(&start_date, &end_date).into())
    }

    #[staticmethod]
    fn parse(date_range: String) -> PyResult<Self> {
        match grammar::DateRange::parse(&date_range) {
            Ok(date_range) => Ok(date_range.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn yesterday() -> PyResult<Self> {
        Ok(grammar::Date::yesterday().day().into())
    }

    #[staticmethod]
    fn today() -> PyResult<Self> {
        Ok(grammar::Date::today().day().into())
    }

    #[staticmethod]
    fn tomorrow() -> PyResult<Self> {
        Ok(grammar::Date::tomorrow().day().into())
    }

    #[staticmethod]
    fn last_month() -> PyResult<Self> {
        Ok(grammar::Date::today().prev_month().into())
    }

    #[staticmethod]
    fn next_month() -> PyResult<Self> {
        Ok(grammar::Date::today().next_month().into())
    }

    #[staticmethod]
    fn this_month() -> PyResult<Self> {
        Ok(grammar::Date::today().month().into())
    }

    #[staticmethod]
    fn this_week() -> PyResult<Self> {
        Ok(grammar::Date::today().week().into())
    }

    #[staticmethod]
    fn last_week() -> PyResult<Self> {
        Ok(grammar::Date::today().prev_week().into())
    }

    #[staticmethod]
    fn next_week() -> PyResult<Self> {
        Ok(grammar::Date::today().next_week().into())
    }

    #[staticmethod]
    fn last_year() -> PyResult<Self> {
        Ok(grammar::Date::today().prev_year().into())
    }

    #[staticmethod]
    fn next_year() -> PyResult<Self> {
        Ok(grammar::Date::today().next_year().into())
    }

    #[staticmethod]
    fn this_year() -> PyResult<Self> {
        Ok(grammar::Date::today().year().into())
    }

    #[staticmethod]
    fn week(date: bradshaw::NaiveDate) -> PyResult<Self> {
        Ok(grammar::Date::from_chrono(&date).week().into())
    }

    #[staticmethod]
    fn month(date: bradshaw::NaiveDate) -> PyResult<Self> {
        Ok(grammar::Date::from_chrono(&date).month().into())
    }

    #[staticmethod]
    fn year(date: bradshaw::NaiveDate) -> PyResult<Self> {
        Ok(grammar::Date::from_chrono(&date).year().into())
    }

    #[getter]
    fn start_date<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDate>> {
        self.0.start_date().to_chrono().into_pyobject(py)
    }

    #[getter]
    fn end_date<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDate>> {
        self.0.end_date().to_chrono().into_pyobject(py)
    }

    #[getter]
    fn start_time<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        self.0.start_time().into_pyobject(py)
    }

    #[getter]
    fn end_time<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        self.0.end_time().into_pyobject(py)
    }

    #[getter]
    fn days<'py>(&self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyDate>>> {
        let mut days = Vec::new();

        for day in self.0.days() {
            days.push(PyDate::from_timestamp(py, day.timestamp())?);
        }

        Ok(days)
    }

    #[getter]
    fn months(&self) -> PyResult<Vec<DateRange>> {
        let mut months = Vec::new();

        for month in self.0.months() {
            months.push(month.into());
        }

        Ok(months)
    }

    #[getter]
    fn weeks(&self) -> PyResult<Vec<DateRange>> {
        let mut weeks = Vec::new();

        for week in self.0.weeks() {
            weeks.push(week.into());
        }

        Ok(weeks)
    }

    #[getter]
    fn years(&self) -> PyResult<Vec<DateRange>> {
        let mut years = Vec::new();

        for year in self.0.years() {
            years.push(year.into());
        }

        Ok(years)
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<DateRange> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<DateRange> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &DateRange, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }
}

impl From<grammar::DateRange> for DateRange {
    fn from(date_range: grammar::DateRange) -> Self {
        DateRange(date_range)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Node(grammar::Node);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Node {
    #[new]
    fn new() -> PyResult<Self> {
        Ok(grammar::Node::new().into())
    }

    #[staticmethod]
    fn construct(
        cpus: u32,
        cores_per_cpu: u32,
        gpus: u32,
        memory_mb: u32,
        billing: u32,
    ) -> PyResult<Self> {
        Ok(grammar::Node::construct(cpus, cores_per_cpu, gpus, memory_mb, billing).into())
    }

    #[getter]
    fn cpus(&self) -> PyResult<u32> {
        Ok(self.0.cpus())
    }

    #[getter]
    fn cores_per_cpu(&self) -> PyResult<u32> {
        Ok(self.0.cores_per_cpu())
    }

    #[getter]
    fn cores(&self) -> PyResult<u32> {
        Ok(self.0.cores())
    }

    #[getter]
    fn gpus(&self) -> PyResult<u32> {
        Ok(self.0.gpus())
    }

    #[getter]
    fn memory_mb(&self) -> PyResult<u32> {
        Ok(self.0.memory_mb())
    }

    #[getter]
    fn memory_gb(&self) -> PyResult<f64> {
        Ok(self.0.memory_gb())
    }

    #[getter]
    fn billing(&self) -> PyResult<u32> {
        Ok(self.0.billing())
    }

    #[setter]
    fn set_cpus(&mut self, cpus: u32) -> PyResult<()> {
        self.0.set_cpus(cpus);
        Ok(())
    }

    #[setter]
    fn set_cores_per_cpu(&mut self, cores_per_cpu: u32) -> PyResult<()> {
        self.0.set_cores_per_cpu(cores_per_cpu);
        Ok(())
    }

    #[setter]
    fn set_gpus(&mut self, gpus: u32) -> PyResult<()> {
        self.0.set_gpus(gpus);
        Ok(())
    }

    #[setter]
    fn set_memory_mb(&mut self, memory_mb: u32) -> PyResult<()> {
        self.0.set_memory_mb(memory_mb);
        Ok(())
    }

    #[setter]
    fn set_billing(&mut self, billing: u32) -> PyResult<()> {
        self.0.set_billing(billing);
        Ok(())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Node> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Node> {
        Ok(self.clone())
    }
}

impl From<grammar::Node> for Node {
    fn from(node: grammar::Node) -> Self {
        Node(node)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Allocation(grammar::Allocation);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Allocation {
    #[new]
    fn new() -> PyResult<Self> {
        Ok(grammar::Allocation::new().into())
    }

    #[staticmethod]
    fn parse(allocation: String) -> PyResult<Self> {
        match grammar::Allocation::parse(&allocation) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_size_and_units(size: f64, units: &str) -> PyResult<Self> {
        match grammar::Allocation::from_size_and_units(size, units) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_string(allocation: &str) -> PyResult<Allocation> {
        match grammar::Allocation::parse(allocation) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn to_string(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    #[getter]
    fn size(&self) -> PyResult<Option<f64>> {
        Ok(self.0.size())
    }

    #[getter]
    fn units(&self) -> PyResult<Option<String>> {
        Ok(self.0.units())
    }

    #[staticmethod]
    fn canonicalize(units: &str) -> PyResult<String> {
        Ok(grammar::Allocation::canonicalize(units))
    }

    #[getter]
    fn is_empty(&self) -> PyResult<bool> {
        Ok(self.0.is_empty())
    }

    #[getter]
    fn is_node_hours(&self) -> PyResult<bool> {
        Ok(self.0.is_node_hours())
    }

    #[getter]
    fn is_core_hours(&self) -> PyResult<bool> {
        Ok(self.0.is_core_hours())
    }

    #[getter]
    fn is_gpu_hours(&self) -> PyResult<bool> {
        Ok(self.0.is_gpu_hours())
    }

    #[getter]
    fn is_cpu_hours(&self) -> PyResult<bool> {
        Ok(self.0.is_cpu_hours())
    }

    #[getter]
    fn is_gb_hours(&self) -> PyResult<bool> {
        Ok(self.0.is_gb_hours())
    }

    #[getter]
    fn is_billing_hours(&self) -> PyResult<bool> {
        Ok(self.0.is_billing_hours())
    }

    fn to_node_hours(&self, node: &Node) -> PyResult<Usage> {
        match self.0.to_node_hours(&node.0) {
            Ok(usage) => Ok(usage.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn to_core_hours(&self, node: &Node) -> PyResult<Usage> {
        match self.0.to_core_hours(&node.0) {
            Ok(usage) => Ok(usage.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn to_gpu_hours(&self, node: &Node) -> PyResult<Usage> {
        match self.0.to_gpu_hours(&node.0) {
            Ok(usage) => Ok(usage.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn to_cpu_hours(&self, node: &Node) -> PyResult<Usage> {
        match self.0.to_cpu_hours(&node.0) {
            Ok(usage) => Ok(usage.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn to_gb_hours(&self, node: &Node) -> PyResult<Usage> {
        match self.0.to_gb_hours(&node.0) {
            Ok(usage) => Ok(usage.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn to_billing_hours(&self, node: &Node) -> PyResult<Usage> {
        match self.0.to_billing_hours(&node.0) {
            Ok(usage) => Ok(usage.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_node_hours(usage: &Usage) -> PyResult<Self> {
        match grammar::Allocation::from_node_hours(&usage.0) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_cpu_hours(usage: &Usage, node: &Node) -> PyResult<Self> {
        match grammar::Allocation::from_cpu_hours(&usage.0, &node.0) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_core_hours(usage: &Usage, node: &Node) -> PyResult<Self> {
        match grammar::Allocation::from_core_hours(&usage.0, &node.0) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_gpu_hours(usage: &Usage, node: &Node) -> PyResult<Self> {
        match grammar::Allocation::from_gpu_hours(&usage.0, &node.0) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_gb_hours(usage: &Usage, node: &Node) -> PyResult<Self> {
        match grammar::Allocation::from_gb_hours(&usage.0, &node.0) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_billing_hours(usage: &Usage, node: &Node) -> PyResult<Self> {
        match grammar::Allocation::from_billing_hours(&usage.0, &node.0) {
            Ok(allocation) => Ok(allocation.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Allocation> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Allocation> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Allocation, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }
}

impl From<grammar::Allocation> for Allocation {
    fn from(allocation: grammar::Allocation) -> Self {
        Allocation(allocation)
    }
}

/// An amount accepted from Python: an `int`, `str` or `decimal.Decimal` is
/// converted exactly, a `float` is rounded to the nearest count.
#[derive(FromPyObject)]
struct AmountArg(Py<PyAny>);

#[cfg(feature = "generate-stubs")]
impl PyStubType for AmountArg {
    fn type_output() -> TypeInfo {
        TypeInfo::builtin("int | float | str | decimal.Decimal")
    }
}

impl AmountArg {
    fn to_usage(&self, py: Python<'_>, unit: &usageunit::UsageUnit) -> PyResult<Usage> {
        let amount = self.0.bind(py);
        let invalid = |e: templemeads::Error| PyErr::new::<PyValueError, _>(format!("{}", e));

        // `bool` is a subclass of `int`, and True is not an amount of money.
        if amount.is_instance_of::<PyBool>() {
            return Err(PyErr::new::<PyTypeError, _>("An amount cannot be a bool"));
        }

        if amount.is_instance_of::<PyInt>() || amount.is_instance_of::<PyString>() {
            let text: String = amount.str()?.extract()?;
            return unit.usage_from_decimal(&text).map(Usage).map_err(invalid);
        }

        if amount.is_instance_of::<PyFloat>() {
            let value: f64 = amount.extract()?;
            return unit.usage(value).map(Usage).map_err(invalid);
        }

        let decimal = py.import("decimal")?.getattr("Decimal")?;

        if amount.is_instance(&decimal)? {
            // Fixed-point notation, never an exponent, so the exact parser
            // reads it as written.
            let text: String = py
                .import("builtins")?
                .getattr("format")?
                .call1((amount, "f"))?
                .extract()?;
            return unit.usage_from_decimal(&text).map(Usage).map_err(invalid);
        }

        Err(PyErr::new::<PyTypeError, _>(format!(
            "An amount must be an int, float, str or decimal.Decimal, not {}",
            amount.get_type().name()?
        )))
    }
}

/// What one count of a Usage means: `counts_per_unit` counts make one of the
/// unit. `UsageUnit("GBP")` is a well-known unit at its default resolution
/// (1000000 counts per pound; 3600 per hour for a time unit such as "NHR");
/// `UsageUnit("CREDITS", counts_per_unit=100)` is any unit, at any resolution.
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone)]
struct UsageUnit(usageunit::UsageUnit);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl UsageUnit {
    #[new]
    #[pyo3(signature = (name, counts_per_unit = None))]
    fn new(name: &str, counts_per_unit: Option<u64>) -> PyResult<Self> {
        let unit = match counts_per_unit {
            Some(counts_per_unit) => usageunit::UsageUnit::new(name, counts_per_unit),
            None => usageunit::UsageUnit::parse(name),
        };

        unit.map(Self)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    #[getter]
    fn name(&self) -> PyResult<String> {
        Ok(self.0.name().to_string())
    }

    #[getter]
    fn counts_per_unit(&self) -> PyResult<u64> {
        Ok(self.0.counts_per_unit())
    }

    #[getter]
    fn is_time(&self) -> PyResult<bool> {
        Ok(self.0.is_time())
    }

    #[getter]
    fn is_currency(&self) -> PyResult<bool> {
        Ok(self.0.is_currency())
    }

    /// An amount of this unit as a Usage. An int, str or decimal.Decimal is
    /// exact (and refused if finer than one count); a float is rounded to the
    /// nearest count.
    fn usage(&self, py: Python<'_>, amount: AmountArg) -> PyResult<Usage> {
        amount.to_usage(py, &self.0)
    }

    /// The amount of this unit a Usage holds.
    fn amount(&self, usage: &Usage) -> PyResult<f64> {
        Ok(self.0.amount(usage.0))
    }

    /// A Usage printed in this unit, e.g. "3.20 GBP" with decimals=2; at the
    /// unit's full resolution if decimals is not given.
    #[pyo3(signature = (usage, decimals = None))]
    fn format(&self, usage: &Usage, decimals: Option<usize>) -> PyResult<String> {
        let amount = usageunit::Amount::new(usage.0, &self.0);
        Ok(match decimals {
            Some(decimals) => format!("{:.*}", decimals, amount),
            None => amount.to_string(),
        })
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.name().to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        Ok(format!(
            "UsageUnit(\"{}\", counts_per_unit={})",
            self.0.name(),
            self.0.counts_per_unit()
        ))
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<UsageUnit>()
            .map(|o| o.0 == self.0)
            .unwrap_or(false)
    }

    fn __hash__(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.0.hash(&mut hasher);
        hasher.finish()
    }
}

/// A Usage together with its unit: prints as "3.200000 GBP", and honours a
/// format spec - f"{amount:.2f}" gives "3.20 GBP".
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone)]
struct Amount(usageunit::Amount);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Amount {
    #[new]
    fn new(usage: &Usage, unit: &UsageUnit) -> PyResult<Self> {
        Ok(Self(usageunit::Amount::new(usage.0, &unit.0)))
    }

    /// The amount as a number of the unit.
    #[getter]
    fn value(&self) -> PyResult<f64> {
        Ok(self.0.value())
    }

    #[getter]
    fn usage(&self) -> PyResult<Usage> {
        Ok(Usage(self.0.usage()))
    }

    #[getter]
    fn unit(&self) -> PyResult<UsageUnit> {
        Ok(UsageUnit(self.0.unit().clone()))
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        Ok(format!("Amount({})", self.0))
    }

    /// Supports a precision, as for a float: "", ".2f", ".2".
    fn __format__(&self, spec: &str) -> PyResult<String> {
        let spec = spec.trim_end_matches('f');

        if spec.is_empty() {
            return Ok(self.0.to_string());
        }

        let decimals = spec
            .strip_prefix('.')
            .and_then(|d| d.parse::<usize>().ok())
            .ok_or_else(|| {
                PyErr::new::<PyValueError, _>(format!(
                    "Unsupported format for an Amount: '{}' - use e.g. '.2f'",
                    spec
                ))
            })?;

        Ok(format!("{:.*}", decimals, self.0))
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<Amount>()
            .map(|o| o.0 == self.0)
            .unwrap_or(false)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Usage(usagereport::Usage);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Usage {
    #[new]
    fn new(usage: u64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::new(usage)))
    }

    #[staticmethod]
    fn from_seconds(seconds: u64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_seconds(seconds)))
    }

    #[staticmethod]
    fn from_minutes(minutes: f64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_minutes(minutes)))
    }

    #[staticmethod]
    fn from_hours(hours: f64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_hours(hours)))
    }

    #[staticmethod]
    fn from_days(days: f64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_days(days)))
    }

    #[staticmethod]
    fn from_weeks(weeks: f64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_weeks(weeks)))
    }

    #[staticmethod]
    fn from_months(months: f64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_months(months)))
    }

    #[staticmethod]
    fn from_years(years: f64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_years(years)))
    }

    /// A usage of `counts` counts. What a count means - a node-second, a
    /// micro-pound - is set by the unit of the report it is in.
    #[staticmethod]
    fn from_counts(counts: u64) -> PyResult<Self> {
        Ok(Self(usagereport::Usage::from_counts(counts)))
    }

    /// The raw count. See `from_counts`.
    #[getter]
    fn counts(&self) -> PyResult<u64> {
        Ok(self.0.counts())
    }

    /// This usage as a human duration, e.g. "3.000 days" - for figures that
    /// really are time, such as limits and queue waits.
    fn as_duration(&self) -> PyResult<String> {
        Ok(self.0.as_duration().to_string())
    }

    #[getter]
    fn seconds(&self) -> PyResult<u64> {
        Ok(self.0.seconds())
    }

    #[getter]
    fn minutes(&self) -> PyResult<f64> {
        Ok(self.0.minutes())
    }

    #[getter]
    fn hours(&self) -> PyResult<f64> {
        Ok(self.0.hours())
    }

    #[getter]
    fn days(&self) -> PyResult<f64> {
        Ok(self.0.days())
    }

    #[getter]
    fn weeks(&self) -> PyResult<f64> {
        Ok(self.0.weeks())
    }

    #[getter]
    fn months(&self) -> PyResult<f64> {
        Ok(self.0.months())
    }

    #[getter]
    fn years(&self) -> PyResult<f64> {
        Ok(self.0.years())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn in_hours(&self) -> PyResult<String> {
        Ok(self.0.in_hours().to_string())
    }

    fn __copy__(&self) -> PyResult<Usage> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Usage> {
        Ok(self.clone())
    }

    fn __add__(&self, other: &Usage) -> PyResult<Self> {
        Ok(Self(self.0 + other.0))
    }

    fn __sub__(&self, other: &Usage) -> PyResult<Self> {
        Ok(Self(self.0 - other.0))
    }

    fn __mul__(&self, other: f64) -> PyResult<Self> {
        Ok(Self(self.0 * other))
    }

    fn __div__(&self, other: f64) -> PyResult<Self> {
        Ok(Self(self.0 / other))
    }

    fn __rmul__(&self, other: f64) -> PyResult<Self> {
        Ok(Self(self.0 * other))
    }

    fn __iadd__(&mut self, other: &Usage) -> PyResult<()> {
        self.0 += other.0;
        Ok(())
    }

    fn __isub__(&mut self, other: &Usage) -> PyResult<()> {
        self.0 -= other.0;
        Ok(())
    }

    fn __imul__(&mut self, other: f64) -> PyResult<()> {
        self.0 *= other;
        Ok(())
    }

    fn __idiv__(&mut self, other: f64) -> PyResult<()> {
        self.0 /= other;
        Ok(())
    }
}

impl From<usagereport::Usage> for Usage {
    fn from(usage: usagereport::Usage) -> Self {
        Usage(usage)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UsageReport(usagereport::UsageReport);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl UsageReport {
    #[new]
    fn new(portal: &PortalIdentifier) -> PyResult<Self> {
        Ok(Self(usagereport::UsageReport::new(&portal.0)))
    }

    fn to_json(&self) -> PyResult<String> {
        match self.0.to_json() {
            Ok(json) => Ok(json),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_json(json: &str) -> PyResult<Self> {
        match usagereport::UsageReport::from_json(json) {
            Ok(report) => Ok(report.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<UsageReport> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<UsageReport> {
        Ok(self.clone())
    }

    /// Raises if the two cannot be summed - a different portal, or a
    /// project whose two reports are in different units.
    fn __add__(&self, other: &UsageReport) -> PyResult<Self> {
        let mut sum = self.0.clone();
        sum.try_add(other.0.clone())
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))?;
        Ok(Self(sum))
    }

    fn __iadd__(&mut self, other: &UsageReport) -> PyResult<()> {
        self.0
            .try_add(other.0.clone())
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    /// The unit every project's report is in, if they share one.
    #[getter]
    fn common_unit(&self) -> PyResult<Option<UsageUnit>> {
        Ok(self.0.common_unit().map(UsageUnit))
    }

    /// The total across every project, if they share a unit; else None.
    fn total(&self) -> PyResult<Option<Amount>> {
        Ok(self.0.total().map(Amount))
    }

    fn __mul__(&self, factor: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() * factor))
    }

    fn __div__(&self, divisor: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() / divisor))
    }

    fn __rmul__(&self, other: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() * other))
    }

    fn __imul__(&mut self, other: f64) -> PyResult<()> {
        self.0 *= other;
        Ok(())
    }

    fn __idiv__(&mut self, other: f64) -> PyResult<()> {
        self.0 /= other;
        Ok(())
    }

    #[getter]
    fn portal(&self) -> PyResult<PortalIdentifier> {
        Ok(self.0.portal().clone().into())
    }

    #[getter]
    fn projects(&self) -> PyResult<Vec<ProjectIdentifier>> {
        Ok(self.0.projects().iter().map(|p| p.clone().into()).collect())
    }

    #[getter]
    fn user_mapping<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let dict = pyo3::types::PyDict::new(py);
        for (user, local_username) in self.0.user_mapping() {
            dict.set_item(
                UserIdentifier::from(user).into_pyobject(py)?,
                local_username.into_pyobject(py)?,
            )?;
        }
        Ok(dict)
    }

    #[getter]
    fn components(&self) -> PyResult<Vec<String>> {
        Ok(self.0.components().iter().map(|c| c.to_string()).collect())
    }

    fn get_report(&self, project: &ProjectIdentifier) -> PyResult<ProjectUsageReport> {
        Ok(self.0.get_report(&project.0).into())
    }

    fn get_component(&self, component: &str) -> PyResult<UsageReport> {
        Ok(self.0.get_component(component).into())
    }

    /// Usage consumed by job attempts that were superseded by a requeue. This
    /// is not included in `total_usage`, which counts only each job's final
    /// attempt - the figure OpenPortal has always reported.
    #[getter]
    fn total_requeue_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_requeue_usage().into())
    }

    /// True consumption: `total_usage` plus `total_requeue_usage`.
    #[getter]
    fn total_usage_including_requeues(&self) -> PyResult<Usage> {
        Ok(self.0.total_usage_including_requeues().into())
    }

    /// The number of requeue events - a job requeued four times counts four.
    #[getter]
    fn num_requeue_events(&self) -> PyResult<u64> {
        Ok(self.0.num_requeue_events())
    }

    /// True if anything about a requeue was recorded for any project.
    #[getter]
    fn has_requeues(&self) -> PyResult<bool> {
        Ok(self.0.has_requeues())
    }

    /// A readable requeue summary for every project that has requeues. Print it.
    fn requeue_report(&self) -> PyResult<String> {
        Ok(self.0.requeue_report())
    }

    /// True if any project's jobs ran inside a reservation.
    #[getter]
    fn has_reservations(&self) -> PyResult<bool> {
        Ok(self.0.has_reservations())
    }

    /// Usage consumed inside any reservation, across every project.
    #[getter]
    fn total_reservation_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_reservation_usage().into())
    }

    /// A readable expansion-factor and job-size summary for every project that
    /// ran any jobs. Print it.
    fn expansion_factor_report(&self) -> PyResult<String> {
        Ok(self.0.expansion_factor_report())
    }

    /// A readable reservation summary for every project that ran inside one.
    /// Print it.
    fn reservation_report(&self) -> PyResult<String> {
        Ok(self.0.reservation_report())
    }

    fn remap_portal(&mut self, new_portal: &PortalIdentifier) -> PyResult<()> {
        self.0
            .remap_portal(&new_portal.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_project(
        &mut self,
        old_project: &ProjectIdentifier,
        new_project: &ProjectIdentifier,
    ) -> PyResult<()> {
        self.0
            .remap_project(&old_project.0, &new_project.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_users(&mut self, new_usermapping: Py<PyAny>, py: Python) -> PyResult<()> {
        let dict = new_usermapping.bind(py);
        let dict = dict
            .cast::<pyo3::types::PyDict>()
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("expected a dict: {:?}", e)))?;
        let mut mapping: HashMap<grammar::UserIdentifier, String> = HashMap::new();
        for (key, value) in dict.iter() {
            let uid: UserIdentifier = key.extract()?;
            let local: String = value.extract()?;
            mapping.insert(uid.0, local);
        }
        self.0
            .remap_users(&mapping)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    #[getter]
    fn total_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_usage().into())
    }

    #[staticmethod]
    fn combine(reports: Py<PyAny>, py: Python) -> PyResult<Self> {
        let reports: Vec<UsageReport> = reports.extract(py)?;

        let reports: Vec<usagereport::UsageReport> = reports.iter().map(|r| r.0.clone()).collect();

        match usagereport::UsageReport::combine(&reports) {
            Ok(report) => Ok(report.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn filter(&self, range: &DateRange) -> PyResult<Self> {
        Ok(self.0.filter(&range.0).into())
    }
}

impl From<usagereport::UsageReport> for UsageReport {
    fn from(usage_report: usagereport::UsageReport) -> Self {
        UsageReport(usage_report)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectUsageReport(usagereport::ProjectUsageReport);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl ProjectUsageReport {
    /// A report for `project`, with its usage in `unit`. Without a unit, the
    /// report can be read but no figures can be added until `set_unit` (or
    /// `set_time_unit`) has said what they are in.
    #[new]
    #[pyo3(signature = (project, unit = None))]
    fn new(project: &ProjectIdentifier, unit: Option<&UsageUnit>) -> PyResult<Self> {
        Ok(Self(match unit {
            Some(unit) => usagereport::ProjectUsageReport::new_in(&project.0, &unit.0),
            None => usagereport::ProjectUsageReport::new(&project.0),
        }))
    }

    /// The unit this report's usage is in, or None for a report from before
    /// units.
    #[getter]
    fn unit(&self) -> PyResult<Option<UsageUnit>> {
        Ok(self.0.unit().cloned().map(UsageUnit))
    }

    /// Declare the unit of this report. Allowed only while it has none; on a
    /// report from before units it declares what the figures already mean,
    /// and changes none of them. Use `convert` to change a unit.
    fn set_unit(&mut self, unit: &UsageUnit) -> PyResult<()> {
        self.0
            .set_unit(&unit.0)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    /// Declare that this report is in the time unit `name` at 3600 counts per
    /// hour, as every report from before units was - in the unit of its
    /// award's allocation. Refuses a currency, and a report with a unit.
    fn set_time_unit(&mut self, name: &str) -> PyResult<()> {
        self.0
            .set_time_unit(name)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    /// The unit `component` is in: its own, else the report's.
    fn component_unit(&self, component: &str) -> PyResult<Option<UsageUnit>> {
        Ok(self.0.component_unit(component).map(UsageUnit))
    }

    /// The components with a unit of their own.
    #[getter]
    fn component_units(&self) -> PyResult<std::collections::HashMap<String, UsageUnit>> {
        Ok(self
            .0
            .component_units()
            .into_iter()
            .map(|(k, v)| (k, UsageUnit(v)))
            .collect())
    }

    /// Give `component` a unit of its own. Refused if it already has figures
    /// in a different unit.
    fn set_component_unit(&mut self, component: &str, unit: &UsageUnit) -> PyResult<()> {
        self.0
            .set_component_unit(component, &unit.0)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    /// The total usage in the report's unit, or None for a report from
    /// before units.
    fn total(&self) -> PyResult<Option<Amount>> {
        Ok(self.0.total().map(Amount))
    }

    /// The total of one component, in that component's unit.
    fn component_total(&self, component: &str) -> PyResult<Option<Amount>> {
        Ok(self.0.component_total(component).map(Amount))
    }

    /// Re-express this report in `to`, multiplying every consumption figure
    /// by `factor` (how many of `to` one of the current unit is worth).
    /// Components keep their meaning.
    fn convert(&mut self, to: &UsageUnit, factor: f64) -> PyResult<()> {
        self.0
            .convert(&to.0, factor)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    fn to_json(&self) -> PyResult<String> {
        match self.0.to_json() {
            Ok(json) => Ok(json),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_json(json: &str) -> PyResult<Self> {
        match usagereport::ProjectUsageReport::from_json(json) {
            Ok(report) => Ok(report.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn in_hours(&self) -> PyResult<String> {
        Ok(self.0.in_hours().to_string())
    }

    fn __copy__(&self) -> PyResult<ProjectUsageReport> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<ProjectUsageReport> {
        Ok(self.clone())
    }

    /// Raises if the two cannot be summed - different projects or units.
    fn __add__(&self, other: &ProjectUsageReport) -> PyResult<Self> {
        let mut sum = self.0.clone();
        sum.try_add(other.0.clone())
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))?;
        Ok(Self(sum))
    }

    fn __iadd__(&mut self, other: &ProjectUsageReport) -> PyResult<()> {
        self.0
            .try_add(other.0.clone())
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    fn __mul__(&self, factor: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() * factor))
    }

    fn __div__(&self, divisor: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() / divisor))
    }

    fn __rmul__(&self, other: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() * other))
    }

    fn __imul__(&mut self, other: f64) -> PyResult<()> {
        self.0 *= other;
        Ok(())
    }

    fn __idiv__(&mut self, other: f64) -> PyResult<()> {
        self.0 /= other;
        Ok(())
    }

    #[getter]
    fn dates<'py>(&self, py: Python<'py>) -> PyResult<Vec<Bound<'py, PyDate>>> {
        let mut dates = Vec::new();

        for date in self.0.dates() {
            dates.push(PyDate::from_timestamp(py, date.timestamp())?);
        }

        Ok(dates)
    }

    #[getter]
    fn components(&self) -> PyResult<Vec<String>> {
        Ok(self.0.components().iter().map(|c| c.to_string()).collect())
    }

    #[getter]
    fn project(&self) -> PyResult<ProjectIdentifier> {
        Ok(self.0.project().clone().into())
    }

    #[getter]
    fn portal(&self) -> PyResult<PortalIdentifier> {
        Ok(self.0.portal().clone().into())
    }

    #[getter]
    fn users(&self) -> PyResult<Vec<UserIdentifier>> {
        Ok(self.0.users().iter().map(|u| u.clone().into()).collect())
    }

    #[getter]
    fn user_mapping<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let dict = pyo3::types::PyDict::new(py);
        for (user, local_username) in self.0.user_mapping() {
            dict.set_item(
                UserIdentifier::from(user).into_pyobject(py)?,
                local_username.into_pyobject(py)?,
            )?;
        }
        Ok(dict)
    }

    #[getter]
    fn unmapped_users(&self) -> PyResult<Vec<String>> {
        Ok(self.0.unmapped_users())
    }

    #[getter]
    fn total_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_usage().into())
    }

    #[getter]
    fn num_jobs(&self) -> PyResult<u64> {
        Ok(self.0.num_jobs())
    }

    #[getter]
    fn total_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.total_wait_seconds())
    }

    #[getter]
    fn average_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.average_wait_seconds())
    }

    /// Total wall-clock runtime of the jobs in this report, in seconds. Not the
    /// same as usage, which weights each second by the fraction of a node held.
    #[getter]
    fn total_runtime_seconds(&self) -> PyResult<u64> {
        Ok(self.0.total_runtime_seconds())
    }

    /// How many jobs the runtime and expansion figures were accumulated over -
    /// the denominator for the means derived from them. Not the same as
    /// `num_jobs`: a job still running when the window closed is counted as a
    /// job but has no runtime to contribute.
    #[getter]
    fn expansion_jobs(&self) -> PyResult<u64> {
        Ok(self.0.expansion_jobs())
    }

    /// The mean runtime of a job, in seconds - the figure that gives a wait its
    /// meaning. Eleven hours of queueing says one thing beside a job that runs
    /// for a day and quite another beside one that runs for five minutes.
    #[getter]
    fn average_runtime_seconds(&self) -> PyResult<u64> {
        Ok(self.0.average_runtime_seconds())
    }

    fn average_runtime_seconds_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.average_runtime_seconds_for_user(user))
    }

    /// One user's total turnaround over their total runtime - their whole share
    /// of the report treated as one job.
    ///
    /// Read beside `expansion_factor_for_user`, which is a mean of ratios. The
    /// gap between the two is the diagnostic: a mean far above this means a
    /// handful of the user's jobs waited a long time and then exited almost
    /// immediately, which one figure alone cannot tell apart from a user who
    /// simply waits.
    fn aggregate_expansion_factor_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.aggregate_expansion_factor_for_user(user))
    }

    /// Mean expansion factor per job: turnaround over runtime,
    /// `(wait + run) / run`, the classical definition used by `sreport`.
    ///
    /// 1.0 is the ideal - a job that ran the instant it became eligible - and
    /// the figure rises with every second spent queueing; 2.0 means jobs spent
    /// as long waiting as running. 0.0 means there were no jobs, not a perfect
    /// score: no real job can score below 1.0.
    ///
    /// Being a mean of ratios, one job that queued for hours and exited in
    /// seconds moves it a long way. That is the point - it is what a user
    /// fighting a job that will not run looks like - but read it alongside
    /// `aggregate_expansion_factor`, which no single job can move much.
    #[getter]
    fn average_expansion_factor(&self) -> PyResult<f64> {
        Ok(self.0.average_expansion_factor())
    }

    /// Total turnaround over total runtime, on the same 1.0-is-ideal scale -
    /// the robust companion to `average_expansion_factor`. A mean far above the
    /// aggregate says a few short jobs waited a long time.
    #[getter]
    fn aggregate_expansion_factor(&self) -> PyResult<f64> {
        Ok(self.0.aggregate_expansion_factor())
    }

    /// Mean expansion factor for one local user - which is where a struggling
    /// user shows up, the project-wide mean having averaged them away.
    fn expansion_factor_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.expansion_factor_for_user(user))
    }

    /// Mean number of cores a job was allocated - many small jobs against a few
    /// large ones. Each job counts once however long it ran, and this cannot be
    /// got from usage: the same core-seconds come from one job on many cores or
    /// many jobs on one core.
    #[getter]
    fn average_cpus_per_job(&self) -> PyResult<f64> {
        Ok(self.0.average_cpus_per_job())
    }

    /// Mean number of GPUs a job was allocated. Zero for a project that ran no
    /// GPU work, which is itself worth knowing on a GPU machine.
    #[getter]
    fn average_gpus_per_job(&self) -> PyResult<f64> {
        Ok(self.0.average_gpus_per_job())
    }

    fn average_cpus_per_job_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.average_cpus_per_job_for_user(user))
    }

    fn average_gpus_per_job_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.average_gpus_per_job_for_user(user))
    }

    /// Usage consumed by job attempts that were superseded by a requeue. Not
    /// included in `total_usage`, which counts only each job's final attempt -
    /// the figure OpenPortal has always reported. Which of the two a project
    /// should be charged for is a policy decision, so both are reported.
    #[getter]
    fn total_requeue_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_requeue_usage().into())
    }

    /// True consumption: `total_usage` plus `total_requeue_usage`.
    #[getter]
    fn total_usage_including_requeues(&self) -> PyResult<Usage> {
        Ok(self.0.total_usage_including_requeues().into())
    }

    /// The number of requeue events - a job requeued four times counts four.
    #[getter]
    fn num_requeue_events(&self) -> PyResult<u64> {
        Ok(self.0.num_requeue_events())
    }

    /// Queue wait accumulated by superseded attempts, in seconds.
    #[getter]
    fn requeue_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.requeue_wait_seconds())
    }

    /// Mean wait per requeue - not per job.
    #[getter]
    fn average_requeue_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.average_requeue_wait_seconds())
    }

    /// Mean total queue wait per job, counting the waits of every attempt.
    #[getter]
    fn average_wait_seconds_including_requeues(&self) -> PyResult<u64> {
        Ok(self.0.average_wait_seconds_including_requeues())
    }

    /// Requeue events by the terminal state of the superseded attempt, e.g.
    /// `NODE_FAIL` (a site problem) against `PREEMPTED` (site policy) against
    /// `CANCELLED`. Returned as a list of `(state, count)` pairs.
    #[getter]
    fn requeue_states(&self) -> PyResult<Vec<(String, u64)>> {
        Ok(self.0.requeue_states())
    }

    /// Requeue usage attributable to superseded attempts that ended in `state`.
    fn requeue_usage_in_state(&self, state: &str) -> PyResult<Usage> {
        Ok(self.0.requeue_usage_in_state(state).into())
    }

    /// Requeue events and usage per interrupting state, worst first, as a list
    /// of `(state, events, usage)` tuples.
    #[getter]
    fn requeue_state_summary(&self) -> PyResult<Vec<(String, u64, Usage)>> {
        Ok(self
            .0
            .requeue_state_summary()
            .into_iter()
            .map(|(state, events, usage)| (state, events, usage.into()))
            .collect())
    }

    /// True if anything about a requeue was recorded for any day.
    #[getter]
    fn has_requeues(&self) -> PyResult<bool> {
        Ok(self.0.has_requeues())
    }

    /// A readable summary of everything this report knows about requeues:
    /// what was reported, what was discarded, what Slurm considers the true
    /// total, and which states did the interrupting - broken down by state, by
    /// day and by user. Print it.
    fn requeue_report(&self) -> PyResult<String> {
        Ok(self.0.requeue_report())
    }

    /// True if any of this project's jobs ran inside a reservation.
    #[getter]
    fn has_reservations(&self) -> PyResult<bool> {
        Ok(self.0.has_reservations())
    }

    /// The reservations this project's jobs ran under.
    #[getter]
    fn reservations(&self) -> PyResult<Vec<String>> {
        Ok(self.0.reservations())
    }

    /// Usage consumed inside `reservation`, counting every attempt - a
    /// superseded attempt held the reservation's nodes exactly as its
    /// replacement did.
    fn reservation_usage(&self, reservation: &str) -> PyResult<Usage> {
        Ok(self.0.reservation_usage(reservation).into())
    }

    /// The part of `reservation_usage` that was discarded by a requeue.
    fn reservation_requeue_usage(&self, reservation: &str) -> PyResult<Usage> {
        Ok(self.0.reservation_requeue_usage(reservation).into())
    }

    fn reservation_jobs(&self, reservation: &str) -> PyResult<u64> {
        Ok(self.0.reservation_jobs(reservation))
    }

    /// Usage consumed inside any reservation.
    #[getter]
    fn total_reservation_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_reservation_usage().into())
    }

    /// Usage consumed outside any reservation.
    #[getter]
    fn usage_outside_reservations(&self) -> PyResult<Usage> {
        Ok(self.0.usage_outside_reservations().into())
    }

    /// Jobs, usage and discarded share per reservation, busiest first, as a list
    /// of `(reservation, jobs, usage, requeued)` tuples.
    #[getter]
    fn reservation_summary(&self) -> PyResult<Vec<(String, u64, Usage, Usage)>> {
        Ok(self
            .0
            .reservation_summary()
            .into_iter()
            .map(|(name, jobs, usage, requeued)| (name, jobs, usage.into(), requeued.into()))
            .collect())
    }

    /// A readable summary of how well this project's jobs were served and what
    /// shape they were - expansion factor and job size, by user and by day.
    /// Print it.
    ///
    /// Both are distribution questions being asked of a single number, so the
    /// per-user table is the point of the report rather than a refinement of it:
    /// a project-wide mean job size of twenty cores can be four 512-core jobs
    /// beside a hundred 2-core ones, describing neither.
    fn expansion_factor_report(&self) -> PyResult<String> {
        Ok(self.0.expansion_factor_report())
    }

    /// A readable summary of what this project ran inside reservations, by
    /// reservation, day and user. Print it.
    ///
    /// Note what it is not: a reservation's utilisation. What a reservation
    /// *held* is a property of the reservation, not of any one project - a
    /// reservation is usually shared - and the job records do not carry it.
    fn reservation_report(&self) -> PyResult<String> {
        Ok(self.0.reservation_report())
    }

    #[getter]
    fn unmapped_usage(&self) -> PyResult<Usage> {
        Ok(self.0.unmapped_usage().into())
    }

    #[getter]
    fn is_complete(&self) -> PyResult<bool> {
        Ok(self.0.is_complete())
    }

    fn usage(&self, user: &UserIdentifier) -> PyResult<Usage> {
        Ok(self.0.usage(&user.0).into())
    }

    fn get_report(&self, date: bradshaw::NaiveDate) -> PyResult<ProjectUsageReport> {
        Ok(self.0.get_report(&grammar::Date::from_chrono(&date)).into())
    }

    fn get_component(&self, component: &str) -> PyResult<ProjectUsageReport> {
        Ok(self.0.get_component(component).into())
    }

    #[staticmethod]
    fn combine(reports: Py<PyAny>, py: Python) -> PyResult<Self> {
        let reports: Vec<ProjectUsageReport> = reports.extract(py)?;

        let reports: Vec<usagereport::ProjectUsageReport> =
            reports.iter().map(|r| r.0.clone()).collect();

        match usagereport::ProjectUsageReport::combine(&reports) {
            Ok(report) => Ok(report.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn add_mapping(&mut self, user: &UserMapping) -> PyResult<()> {
        match self.0.add_mapping(&user.0) {
            Ok(()) => Ok(()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn add_mappings(&mut self, users: Py<PyAny>, py: Python) -> PyResult<()> {
        let mappings: Vec<UserMapping> = users.extract(py)?;
        let mappings: Vec<grammar::UserMapping> = mappings.iter().map(|m| m.0.clone()).collect();

        match self.0.add_mappings(&mappings) {
            Ok(()) => Ok(()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn set_project(&mut self, project: &ProjectIdentifier) -> PyResult<()> {
        self.0.set_project(&project.0);
        Ok(())
    }

    fn scale_total(&mut self, factor: f64) -> PyResult<()> {
        self.0.scale_total(factor);
        Ok(())
    }

    fn set_report(
        &mut self,
        date: bradshaw::NaiveDate,
        report: &DailyProjectUsageReport,
    ) -> PyResult<()> {
        self.0
            .set_report(&grammar::Date::from_chrono(&date), &report.0)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    fn add_report(
        &mut self,
        date: bradshaw::NaiveDate,
        report: &DailyProjectUsageReport,
    ) -> PyResult<()> {
        self.0
            .add_report(&grammar::Date::from_chrono(&date), &report.0)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("{}", e)))
    }

    #[pyo3(signature = (with_usage_only = true))]
    fn daily_reports(&self, with_usage_only: bool) -> PyResult<Vec<DailyProjectUsageReport>> {
        Ok(self
            .0
            .daily_reports(with_usage_only)
            .into_iter()
            .map(|r| r.into())
            .collect())
    }

    fn set_complete(&mut self) -> PyResult<()> {
        self.0.set_complete();
        Ok(())
    }

    fn set_day_complete(&mut self, date: bradshaw::NaiveDate) -> PyResult<()> {
        self.0.set_day_complete(&grammar::Date::from_chrono(&date));
        Ok(())
    }

    fn to_usage_report(&self) -> UsageReport {
        self.0.to_usage_report().into()
    }

    fn remap_project(&mut self, new_project: &ProjectIdentifier) -> PyResult<()> {
        self.0
            .remap_project(&new_project.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_portal(&mut self, new_portal: &PortalIdentifier) -> PyResult<()> {
        self.0
            .remap_portal(&new_portal.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_users(&mut self, new_usermapping: Py<PyAny>, py: Python) -> PyResult<()> {
        let dict = new_usermapping.bind(py);
        let dict = dict
            .cast::<pyo3::types::PyDict>()
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("expected a dict: {:?}", e)))?;
        let mut mapping: HashMap<grammar::UserIdentifier, String> = HashMap::new();
        for (key, value) in dict.iter() {
            let uid: UserIdentifier = key.extract()?;
            let local: String = value.extract()?;
            mapping.insert(uid.0, local);
        }
        self.0
            .remap_users(&mapping)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn filter(&self, range: &DateRange) -> PyResult<Self> {
        Ok(self.0.filter(&range.0).into())
    }
}

impl From<usagereport::ProjectUsageReport> for ProjectUsageReport {
    fn from(project_usage_report: usagereport::ProjectUsageReport) -> Self {
        ProjectUsageReport(project_usage_report)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectStorageReport(storagereport::ProjectStorageReport);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl ProjectStorageReport {
    #[new]
    fn new(project: &ProjectIdentifier) -> PyResult<Self> {
        Ok(Self(storagereport::ProjectStorageReport::new(&project.0)))
    }

    fn to_json(&self) -> PyResult<String> {
        match self.0.to_json() {
            Ok(json) => Ok(json),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_json(json: &str) -> PyResult<Self> {
        match storagereport::ProjectStorageReport::from_json(json) {
            Ok(report) => Ok(report.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<ProjectStorageReport> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<ProjectStorageReport> {
        Ok(self.clone())
    }

    #[getter]
    fn project(&self) -> PyResult<ProjectIdentifier> {
        Ok(self.0.project().clone().into())
    }

    #[getter]
    fn generated_at<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.generated_at().timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn project_quotas<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let dict = pyo3::types::PyDict::new(py);
        for (volume, quota) in self.0.project_quotas() {
            dict.set_item(
                Volume::from(volume.clone()).into_pyobject(py)?,
                Quota::from(quota.clone()).into_pyobject(py)?,
            )?;
        }
        Ok(dict)
    }

    #[getter]
    fn user_quotas<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let outer = pyo3::types::PyDict::new(py);
        for (user, quotas) in self.0.user_quotas() {
            let inner = pyo3::types::PyDict::new(py);
            for (volume, quota) in quotas {
                inner.set_item(
                    Volume::from(volume.clone()).into_pyobject(py)?,
                    Quota::from(quota.clone()).into_pyobject(py)?,
                )?;
            }
            outer.set_item(UserIdentifier::from(user.clone()).into_pyobject(py)?, inner)?;
        }
        Ok(outer)
    }

    #[getter]
    fn users(&self) -> PyResult<Vec<UserIdentifier>> {
        Ok(self.0.users().iter().map(|u| u.clone().into()).collect())
    }

    #[getter]
    fn user_mapping<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let dict = pyo3::types::PyDict::new(py);
        for (user, local_username) in self.0.user_mapping() {
            dict.set_item(
                UserIdentifier::from(user).into_pyobject(py)?,
                local_username.into_pyobject(py)?,
            )?;
        }
        Ok(dict)
    }

    fn is_empty(&self) -> PyResult<bool> {
        Ok(self.0.is_empty())
    }

    /// Return all snapshots sorted by date (oldest first), each as a
    /// `ProjectStorageReport`. Includes both historical entries and the current
    /// top-level snapshot. When `with_usage_only=True` (default), only snapshots
    /// with quota data are returned. When `False`, every calendar date between
    /// the earliest and latest snapshot is included (empty reports for missing
    /// days), mirroring `ProjectUsageReport.daily_reports()`.
    #[pyo3(signature = (with_usage_only = true))]
    fn daily_reports(&self, with_usage_only: bool) -> PyResult<Vec<ProjectStorageReport>> {
        Ok(self
            .0
            .daily_reports(with_usage_only)
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// Return the snapshot for a specific calendar date as a
    /// `ProjectStorageReport`. Returns the top-level data if `date` matches
    /// the current snapshot's date, or an empty report if not found.
    fn get_report(&self, date: bradshaw::NaiveDate) -> PyResult<ProjectStorageReport> {
        Ok(self.0.get_report(&grammar::Date::from_chrono(&date)).into())
    }

    fn __add__(&self, other: &ProjectStorageReport) -> PyResult<ProjectStorageReport> {
        Ok(ProjectStorageReport(self.0.clone() + other.0.clone()))
    }

    fn __iadd__(&mut self, other: ProjectStorageReport) -> PyResult<()> {
        self.0 += other.0;
        Ok(())
    }

    fn remap_project(&mut self, new_project: &ProjectIdentifier) -> PyResult<()> {
        self.0
            .remap_project(&new_project.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_portal(&mut self, new_portal: &PortalIdentifier) -> PyResult<()> {
        self.0
            .remap_portal(&new_portal.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_users(&mut self, new_usermapping: Py<PyAny>, py: Python) -> PyResult<()> {
        let dict = new_usermapping.bind(py);
        let dict = dict
            .cast::<pyo3::types::PyDict>()
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("expected a dict: {:?}", e)))?;
        let mut mapping: HashMap<grammar::UserIdentifier, String> = HashMap::new();
        for (key, value) in dict.iter() {
            let uid: UserIdentifier = key.extract()?;
            let local: String = value.extract()?;
            mapping.insert(uid.0, local);
        }
        self.0
            .remap_users(&mapping)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    #[staticmethod]
    fn combine(reports: Vec<ProjectStorageReport>) -> PyResult<ProjectStorageReport> {
        let inner: Vec<storagereport::ProjectStorageReport> =
            reports.into_iter().map(|r| r.0).collect();
        match storagereport::ProjectStorageReport::combine(&inner) {
            Ok(combined) => Ok(combined.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn filter(&self, range: &DateRange) -> PyResult<Self> {
        Ok(self.0.filter(&range.0).into())
    }

    fn to_storage_report(&self) -> StorageReport {
        self.0.to_storage_report().into()
    }
}

impl From<storagereport::ProjectStorageReport> for ProjectStorageReport {
    fn from(report: storagereport::ProjectStorageReport) -> Self {
        ProjectStorageReport(report)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StorageReport(storagereport::StorageReport);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl StorageReport {
    #[new]
    fn new(portal: &PortalIdentifier) -> PyResult<Self> {
        Ok(Self(storagereport::StorageReport::new(&portal.0)))
    }

    fn to_json(&self) -> PyResult<String> {
        match self.0.to_json() {
            Ok(json) => Ok(json),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[staticmethod]
    fn from_json(json: &str) -> PyResult<Self> {
        match storagereport::StorageReport::from_json(json) {
            Ok(report) => Ok(report.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<StorageReport> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<StorageReport> {
        Ok(self.clone())
    }

    #[getter]
    fn portal(&self) -> PyResult<PortalIdentifier> {
        Ok(self.0.portal().clone().into())
    }

    #[getter]
    fn projects(&self) -> PyResult<Vec<ProjectIdentifier>> {
        Ok(self.0.projects().iter().map(|p| p.clone().into()).collect())
    }

    #[getter]
    fn user_mapping<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, pyo3::types::PyDict>> {
        let dict = pyo3::types::PyDict::new(py);
        for (user, local_username) in self.0.user_mapping() {
            dict.set_item(
                UserIdentifier::from(user).into_pyobject(py)?,
                local_username.into_pyobject(py)?,
            )?;
        }
        Ok(dict)
    }

    fn get_report(&self, project: &ProjectIdentifier) -> PyResult<ProjectStorageReport> {
        Ok(self.0.get_report(&project.0).into())
    }

    fn is_empty(&self) -> PyResult<bool> {
        Ok(self.0.is_empty())
    }

    fn __add__(&self, other: &StorageReport) -> PyResult<StorageReport> {
        Ok(StorageReport(self.0.clone() + other.0.clone()))
    }

    fn __iadd__(&mut self, other: StorageReport) -> PyResult<()> {
        self.0 += other.0;
        Ok(())
    }

    fn remap_portal(&mut self, new_portal: &PortalIdentifier) -> PyResult<()> {
        self.0
            .remap_portal(&new_portal.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_project(
        &mut self,
        old_project: &ProjectIdentifier,
        new_project: &ProjectIdentifier,
    ) -> PyResult<()> {
        self.0
            .remap_project(&old_project.0, &new_project.0)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remap_users(&mut self, new_usermapping: Py<PyAny>, py: Python) -> PyResult<()> {
        let dict = new_usermapping.bind(py);
        let dict = dict
            .cast::<pyo3::types::PyDict>()
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("expected a dict: {:?}", e)))?;
        let mut mapping: HashMap<grammar::UserIdentifier, String> = HashMap::new();
        for (key, value) in dict.iter() {
            let uid: UserIdentifier = key.extract()?;
            let local: String = value.extract()?;
            mapping.insert(uid.0, local);
        }
        self.0
            .remap_users(&mapping)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    #[staticmethod]
    fn combine(reports: Vec<StorageReport>) -> PyResult<StorageReport> {
        let inner: Vec<storagereport::StorageReport> = reports.into_iter().map(|r| r.0).collect();
        match storagereport::StorageReport::combine(&inner) {
            Ok(combined) => Ok(combined.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn filter(&self, range: &DateRange) -> PyResult<Self> {
        Ok(self.0.filter(&range.0).into())
    }
}

impl From<storagereport::StorageReport> for StorageReport {
    fn from(report: storagereport::StorageReport) -> Self {
        StorageReport(report)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DailyProjectUsageReport(usagereport::DailyProjectUsageReport);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl DailyProjectUsageReport {
    #[new]
    fn new() -> PyResult<Self> {
        Ok(Self(usagereport::DailyProjectUsageReport::default()))
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn in_hours(&self) -> PyResult<String> {
        Ok(self.0.in_hours().to_string())
    }

    fn __copy__(&self) -> PyResult<DailyProjectUsageReport> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<DailyProjectUsageReport> {
        Ok(self.clone())
    }

    fn __add__(&self, other: &DailyProjectUsageReport) -> PyResult<Self> {
        Ok(Self(self.0.clone() + other.0.clone()))
    }

    fn __iadd__(&mut self, other: &DailyProjectUsageReport) -> PyResult<()> {
        self.0 += other.0.clone();
        Ok(())
    }

    fn __mul__(&self, factor: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() * factor))
    }

    fn __div__(&self, divisor: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() / divisor))
    }

    fn __rmul__(&self, other: f64) -> PyResult<Self> {
        Ok(Self(self.0.clone() * other))
    }

    fn __imul__(&mut self, other: f64) -> PyResult<()> {
        self.0 *= other;
        Ok(())
    }

    fn __idiv__(&mut self, other: f64) -> PyResult<()> {
        self.0 /= other;
        Ok(())
    }

    fn usage(&self, user: &str) -> PyResult<Usage> {
        Ok(self.0.usage(user).into())
    }

    #[getter]
    fn num_jobs(&self) -> PyResult<u64> {
        Ok(self.0.num_jobs())
    }

    fn num_jobs_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.num_jobs_for_user(user))
    }

    #[getter]
    fn total_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.total_wait_seconds())
    }

    fn wait_seconds_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.wait_seconds_for_user(user))
    }

    fn average_wait_seconds_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.average_wait_seconds_for_user(user))
    }

    #[getter]
    fn is_consistent(&self) -> PyResult<bool> {
        Ok(self.0.is_consistent())
    }

    #[getter]
    fn average_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.average_wait_seconds())
    }

    fn local_users(&self) -> PyResult<Vec<String>> {
        Ok(self.0.local_users().clone())
    }

    #[getter]
    fn components(&self) -> PyResult<Vec<String>> {
        Ok(self.0.components().clone())
    }

    #[getter]
    fn total_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_usage().into())
    }

    fn add_usage(&mut self, user: &str, usage: &Usage) -> PyResult<()> {
        self.0.add_usage(user, usage.0);
        Ok(())
    }

    fn add_unattributed_usage(&mut self, usage: &Usage) -> PyResult<()> {
        self.0.add_unattributed_usage(usage.0);
        Ok(())
    }

    fn add_component_usage(&mut self, component: &str, user: &str, usage: &Usage) -> PyResult<()> {
        self.0.add_component_usage(component, user, usage.0);
        Ok(())
    }

    fn add_unattributed_component_usage(&mut self, component: &str, usage: &Usage) -> PyResult<()> {
        self.0.add_unattributed_component_usage(component, usage.0);
        Ok(())
    }

    fn set_usage(&mut self, user: &str, usage: &Usage) -> PyResult<()> {
        self.0.set_usage(user, usage.0);
        Ok(())
    }

    fn set_unattributed_usage(&mut self, usage: &Usage) -> PyResult<()> {
        self.0.set_unattributed_usage(usage.0);
        Ok(())
    }

    fn set_component_usage(&mut self, component: &str, user: &str, usage: &Usage) -> PyResult<()> {
        self.0.set_component_usage(component, user, usage.0);
        Ok(())
    }

    fn set_unattributed_component_usage(&mut self, component: &str, usage: &Usage) -> PyResult<()> {
        self.0.set_unattributed_component_usage(component, usage.0);
        Ok(())
    }

    fn set_complete(&mut self) -> PyResult<()> {
        self.0.set_complete();
        Ok(())
    }

    fn get_component(&self, component: &str) -> PyResult<DailyProjectUsageReport> {
        Ok(self.0.get_component(component).into())
    }

    /// Total wall-clock runtime of the jobs in this report, in seconds. Not the
    /// same as usage, which weights each second by the fraction of a node held.
    #[getter]
    fn total_runtime_seconds(&self) -> PyResult<u64> {
        Ok(self.0.total_runtime_seconds())
    }

    /// How many jobs the runtime and expansion figures were accumulated over -
    /// the denominator for the means derived from them. Not the same as
    /// `num_jobs`: a job still running when the window closed is counted as a
    /// job but has no runtime to contribute.
    #[getter]
    fn expansion_jobs(&self) -> PyResult<u64> {
        Ok(self.0.expansion_jobs())
    }

    /// The mean runtime of a job, in seconds - the figure that gives a wait its
    /// meaning. Eleven hours of queueing says one thing beside a job that runs
    /// for a day and quite another beside one that runs for five minutes.
    #[getter]
    fn average_runtime_seconds(&self) -> PyResult<u64> {
        Ok(self.0.average_runtime_seconds())
    }

    fn average_runtime_seconds_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.average_runtime_seconds_for_user(user))
    }

    /// One user's total turnaround over their total runtime - their whole share
    /// of the report treated as one job.
    ///
    /// Read beside `expansion_factor_for_user`, which is a mean of ratios. The
    /// gap between the two is the diagnostic: a mean far above this means a
    /// handful of the user's jobs waited a long time and then exited almost
    /// immediately, which one figure alone cannot tell apart from a user who
    /// simply waits.
    fn aggregate_expansion_factor_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.aggregate_expansion_factor_for_user(user))
    }

    /// Mean expansion factor per job: turnaround over runtime,
    /// `(wait + run) / run`, the classical definition used by `sreport`.
    ///
    /// 1.0 is the ideal - a job that ran the instant it became eligible - and
    /// the figure rises with every second spent queueing; 2.0 means jobs spent
    /// as long waiting as running. 0.0 means there were no jobs, not a perfect
    /// score: no real job can score below 1.0.
    ///
    /// Being a mean of ratios, one job that queued for hours and exited in
    /// seconds moves it a long way. That is the point - it is what a user
    /// fighting a job that will not run looks like - but read it alongside
    /// `aggregate_expansion_factor`, which no single job can move much.
    #[getter]
    fn average_expansion_factor(&self) -> PyResult<f64> {
        Ok(self.0.average_expansion_factor())
    }

    /// Total turnaround over total runtime, on the same 1.0-is-ideal scale -
    /// the robust companion to `average_expansion_factor`. A mean far above the
    /// aggregate says a few short jobs waited a long time.
    #[getter]
    fn aggregate_expansion_factor(&self) -> PyResult<f64> {
        Ok(self.0.aggregate_expansion_factor())
    }

    /// Mean expansion factor for one local user - which is where a struggling
    /// user shows up, the project-wide mean having averaged them away.
    fn expansion_factor_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.expansion_factor_for_user(user))
    }

    /// Mean number of cores a job was allocated - many small jobs against a few
    /// large ones. Each job counts once however long it ran, and this cannot be
    /// got from usage: the same core-seconds come from one job on many cores or
    /// many jobs on one core.
    #[getter]
    fn average_cpus_per_job(&self) -> PyResult<f64> {
        Ok(self.0.average_cpus_per_job())
    }

    /// Mean number of GPUs a job was allocated. Zero for a project that ran no
    /// GPU work, which is itself worth knowing on a GPU machine.
    #[getter]
    fn average_gpus_per_job(&self) -> PyResult<f64> {
        Ok(self.0.average_gpus_per_job())
    }

    fn average_cpus_per_job_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.average_cpus_per_job_for_user(user))
    }

    fn average_gpus_per_job_for_user(&self, user: &str) -> PyResult<f64> {
        Ok(self.0.average_gpus_per_job_for_user(user))
    }

    fn runtime_seconds_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.runtime_seconds_for_user(user))
    }

    /// The cores allocated to this day's jobs, summed over jobs - the numerator
    /// of `average_cpus_per_job`.
    #[getter]
    fn total_allocated_cpus(&self) -> PyResult<u64> {
        Ok(self.0.total_allocated_cpus())
    }

    /// The GPUs allocated to this day's jobs, summed over jobs.
    #[getter]
    fn total_allocated_gpus(&self) -> PyResult<u64> {
        Ok(self.0.total_allocated_gpus())
    }

    /// Usage this user consumed on attempts superseded by a requeue.
    fn requeue_usage(&self, user: &str) -> PyResult<Usage> {
        Ok(self.0.requeue_usage(user).into())
    }

    /// Usage consumed by job attempts that were superseded by a requeue. Not
    /// included in `total_usage` - see `ProjectUsageReport`.
    #[getter]
    fn total_requeue_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_requeue_usage().into())
    }

    /// True consumption: `total_usage` plus `total_requeue_usage`.
    #[getter]
    fn total_usage_including_requeues(&self) -> PyResult<Usage> {
        Ok(self.0.total_usage_including_requeues().into())
    }

    /// The number of requeue events - a job requeued four times counts four.
    #[getter]
    fn num_requeue_events(&self) -> PyResult<u64> {
        Ok(self.0.num_requeue_events())
    }

    fn requeue_events_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.requeue_events_for_user(user))
    }

    /// Queue wait accumulated by superseded attempts, in seconds.
    #[getter]
    fn requeue_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.requeue_wait_seconds())
    }

    fn requeue_wait_seconds_for_user(&self, user: &str) -> PyResult<u64> {
        Ok(self.0.requeue_wait_seconds_for_user(user))
    }

    /// Mean wait per requeue - not per job.
    #[getter]
    fn average_requeue_wait_seconds(&self) -> PyResult<u64> {
        Ok(self.0.average_requeue_wait_seconds())
    }

    /// Mean total queue wait per job, counting the waits of every attempt.
    #[getter]
    fn average_wait_seconds_including_requeues(&self) -> PyResult<u64> {
        Ok(self.0.average_wait_seconds_including_requeues())
    }

    /// Requeue events by the terminal state of the superseded attempt, as a
    /// list of `(state, count)` pairs.
    #[getter]
    fn requeue_states(&self) -> PyResult<Vec<(String, u64)>> {
        Ok(self.0.requeue_states())
    }

    fn requeue_events_in_state(&self, state: &str) -> PyResult<u64> {
        Ok(self.0.requeue_events_in_state(state))
    }

    fn requeue_usage_in_state(&self, state: &str) -> PyResult<Usage> {
        Ok(self.0.requeue_usage_in_state(state).into())
    }

    /// Requeue events and usage per interrupting state, worst first, as a list
    /// of `(state, events, usage)` tuples.
    #[getter]
    fn requeue_state_summary(&self) -> PyResult<Vec<(String, u64, Usage)>> {
        Ok(self
            .0
            .requeue_state_summary()
            .into_iter()
            .map(|(state, events, usage)| (state, events, usage.into()))
            .collect())
    }

    /// True if anything about a requeue was recorded for this day.
    #[getter]
    fn has_requeues(&self) -> PyResult<bool> {
        Ok(self.0.has_requeues())
    }

    /// True if any of this day's jobs ran inside a reservation.
    #[getter]
    fn has_reservations(&self) -> PyResult<bool> {
        Ok(self.0.has_reservations())
    }

    #[getter]
    fn reservations(&self) -> PyResult<Vec<String>> {
        Ok(self.0.reservations())
    }

    fn reservation_usage(&self, reservation: &str) -> PyResult<Usage> {
        Ok(self.0.reservation_usage(reservation).into())
    }

    fn reservation_usage_for_user(&self, reservation: &str, user: &str) -> PyResult<Usage> {
        Ok(self.0.reservation_usage_for_user(reservation, user).into())
    }

    fn reservation_requeue_usage(&self, reservation: &str) -> PyResult<Usage> {
        Ok(self.0.reservation_requeue_usage(reservation).into())
    }

    fn reservation_jobs(&self, reservation: &str) -> PyResult<u64> {
        Ok(self.0.reservation_jobs(reservation))
    }

    fn reservation_users(&self, reservation: &str) -> PyResult<Vec<String>> {
        Ok(self.0.reservation_users(reservation))
    }

    #[getter]
    fn total_reservation_usage(&self) -> PyResult<Usage> {
        Ok(self.0.total_reservation_usage().into())
    }

    #[getter]
    fn usage_outside_reservations(&self) -> PyResult<Usage> {
        Ok(self.0.usage_outside_reservations().into())
    }

    /// Jobs, usage and discarded share per reservation, busiest first.
    #[getter]
    fn reservation_summary(&self) -> PyResult<Vec<(String, u64, Usage, Usage)>> {
        Ok(self
            .0
            .reservation_summary()
            .into_iter()
            .map(|(name, jobs, usage, requeued)| (name, jobs, usage.into(), requeued.into()))
            .collect())
    }

    /// The local users who lost work to a requeue on this day.
    #[getter]
    fn requeue_users(&self) -> PyResult<Vec<String>> {
        Ok(self.0.requeue_users())
    }

    /// The components for which requeue usage was recorded.
    #[getter]
    fn requeue_components(&self) -> PyResult<Vec<String>> {
        Ok(self.0.requeue_components())
    }

    fn total_requeue_component_usage(&self, component: &str) -> PyResult<Usage> {
        Ok(self.0.total_requeue_component_usage(component).into())
    }

    #[getter]
    fn is_complete(&self) -> PyResult<bool> {
        Ok(self.0.is_complete())
    }
}

impl From<usagereport::DailyProjectUsageReport> for DailyProjectUsageReport {
    fn from(daily_project_usage_report: usagereport::DailyProjectUsageReport) -> Self {
        DailyProjectUsageReport(daily_project_usage_report)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Destination(destination::Destination);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Destination {
    #[new]
    fn new(destination: &str) -> PyResult<Self> {
        match destination::Destination::parse(destination) {
            Ok(destination) => Ok(Self(destination)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[getter]
    fn agents(&self) -> PyResult<Vec<String>> {
        Ok(self.0.agents().clone())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Destination> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Destination> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_dest) = other.extract::<Destination>() {
            self.0 == other_dest.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare Destination with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.to_string().hash(&mut hasher);
        Ok(hasher.finish())
    }

    fn reverse(&self) -> PyResult<Destination> {
        Ok(Destination(self.0.reverse()))
    }
}

impl From<destination::Destination> for Destination {
    fn from(destination: destination::Destination) -> Self {
        Destination(destination)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Instruction(grammar::Instruction);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Instruction {
    #[new]
    fn new(instruction: &str) -> PyResult<Self> {
        match grammar::Instruction::parse(instruction) {
            Ok(instruction) => Ok(Self(instruction)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Instruction> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Instruction> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_instr) = other.extract::<Instruction>() {
            self.0 == other_instr.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare Instruction with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.to_string().hash(&mut hasher);
        Ok(hasher.finish())
    }

    #[getter]
    fn command(&self) -> PyResult<String> {
        Ok(self.0.command())
    }

    #[getter]
    fn arguments(&self) -> PyResult<Vec<String>> {
        Ok(self.0.arguments().clone())
    }
}

impl From<grammar::Instruction> for Instruction {
    fn from(instruction: grammar::Instruction) -> Self {
        Instruction(instruction)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Uuid(uuid::Uuid);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Uuid {
    #[new]
    fn new(uuid: &str) -> PyResult<Self> {
        match uuid::Uuid::parse_str(uuid) {
            Ok(uuid) => Ok(Self(uuid)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Uuid> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Uuid> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_uuid) = other.extract::<Uuid>() {
            self.0 == other_uuid.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare Uuid with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.hash(&mut hasher);
        Ok(hasher.finish())
    }

    #[staticmethod]
    fn from_string(uuid: &str) -> PyResult<Uuid> {
        uuid::Uuid::parse_str(uuid)
            .map(Uuid)
            .map_err(|e| PyErr::new::<PyValueError, _>(format!("Invalid UUID '{}': {}", uuid, e)))
    }

    fn to_string(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }
}

impl From<uuid::Uuid> for Uuid {
    fn from(uuid: uuid::Uuid) -> Self {
        Uuid(uuid)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Status(job::Status);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Status {
    #[new]
    fn new(status: &str) -> PyResult<Self> {
        match status.parse::<job::Status>() {
            Ok(status) => Ok(Self(status)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Status> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Status> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_status) = other.extract::<Status>() {
            self.0 == other_status.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare Status with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    #[staticmethod]
    fn created() -> PyResult<Status> {
        Ok(Status(job::Status::Created))
    }

    #[staticmethod]
    fn pending() -> PyResult<Status> {
        Ok(Status(job::Status::Pending))
    }

    #[staticmethod]
    fn running() -> PyResult<Status> {
        Ok(Status(job::Status::Running))
    }

    #[staticmethod]
    fn complete() -> PyResult<Status> {
        Ok(Status(job::Status::Complete))
    }

    #[staticmethod]
    fn error() -> PyResult<Status> {
        Ok(Status(job::Status::Error))
    }

    #[staticmethod]
    fn duplicate() -> PyResult<Status> {
        Ok(Status(job::Status::Duplicate))
    }
}

impl From<job::Status> for Status {
    fn from(status: job::Status) -> Self {
        Status(status)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserIdentifier(grammar::UserIdentifier);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl UserIdentifier {
    #[new]
    fn new(identifier: &str) -> PyResult<Self> {
        match grammar::UserIdentifier::parse(identifier) {
            Ok(user_identifier) => Ok(Self(user_identifier)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __copy__(&self) -> PyResult<UserIdentifier> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<UserIdentifier> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_uid) = other.extract::<UserIdentifier>() {
            self.0 == other_uid.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare UserIdentifier with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    #[getter]
    fn username(&self) -> PyResult<String> {
        Ok(self.0.username().clone())
    }

    #[getter]
    fn project(&self) -> PyResult<String> {
        Ok(self.0.project().clone())
    }

    #[getter]
    fn portal(&self) -> PyResult<String> {
        Ok(self.0.portal().clone())
    }

    #[getter]
    fn project_identifier(&self) -> PyResult<ProjectIdentifier> {
        Ok(self.0.project_identifier().clone().into())
    }

    #[getter]
    fn portal_identifier(&self) -> PyResult<PortalIdentifier> {
        Ok(self.0.portal_identifier().clone().into())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.hash(&mut hasher);
        Ok(hasher.finish())
    }
}

impl From<grammar::UserIdentifier> for UserIdentifier {
    fn from(user_identifier: grammar::UserIdentifier) -> Self {
        UserIdentifier(user_identifier)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectIdentifier(grammar::ProjectIdentifier);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl ProjectIdentifier {
    #[new]
    fn new(identifier: &str) -> PyResult<Self> {
        match grammar::ProjectIdentifier::parse(identifier) {
            Ok(project_identifier) => Ok(Self(project_identifier)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[getter]
    fn project(&self) -> PyResult<String> {
        Ok(self.0.project().clone())
    }

    #[getter]
    fn portal(&self) -> PyResult<String> {
        Ok(self.0.portal().clone())
    }

    #[getter]
    fn portal_identifier(&self) -> PyResult<PortalIdentifier> {
        Ok(self.0.portal_identifier().clone().into())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<ProjectIdentifier> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<ProjectIdentifier> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_pid) = other.extract::<ProjectIdentifier>() {
            self.0 == other_pid.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare ProjectIdentifier with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.hash(&mut hasher);
        Ok(hasher.finish())
    }
}

impl From<grammar::ProjectIdentifier> for ProjectIdentifier {
    fn from(project_identifier: grammar::ProjectIdentifier) -> Self {
        ProjectIdentifier(project_identifier)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PortalIdentifier(portal_identifier::PortalIdentifier);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl PortalIdentifier {
    #[new]
    fn new(identifier: &str) -> PyResult<Self> {
        match portal_identifier::PortalIdentifier::parse(identifier) {
            Ok(portal_identifier) => Ok(Self(portal_identifier)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[getter]
    fn portal(&self) -> PyResult<String> {
        Ok(self.0.portal().clone())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<PortalIdentifier> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<PortalIdentifier> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_pid) = other.extract::<PortalIdentifier>() {
            self.0 == other_pid.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare PortalIdentifier with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.hash(&mut hasher);
        Ok(hasher.finish())
    }
}

impl From<portal_identifier::PortalIdentifier> for PortalIdentifier {
    fn from(portal_identifier: portal_identifier::PortalIdentifier) -> Self {
        PortalIdentifier(portal_identifier)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserMapping(grammar::UserMapping);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl UserMapping {
    #[new]
    fn new(identifier: &str) -> PyResult<Self> {
        match grammar::UserMapping::parse(identifier) {
            Ok(user_mapping) => Ok(Self(user_mapping)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[getter]
    fn user(&self) -> PyResult<UserIdentifier> {
        Ok(self.0.user().clone().into())
    }

    #[getter]
    fn local_user(&self) -> PyResult<String> {
        Ok(self.0.local_user().to_string())
    }

    #[getter]
    fn local_group(&self) -> PyResult<String> {
        Ok(self.0.local_group().to_string())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<UserMapping> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<UserMapping> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &UserMapping, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }
}

impl From<grammar::UserMapping> for UserMapping {
    fn from(user_mapping: grammar::UserMapping) -> Self {
        UserMapping(user_mapping)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectMapping(grammar::ProjectMapping);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl ProjectMapping {
    #[new]
    fn new(identifier: &str) -> PyResult<Self> {
        match grammar::ProjectMapping::parse(identifier) {
            Ok(project_mapping) => Ok(Self(project_mapping)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    #[getter]
    fn project(&self) -> PyResult<ProjectIdentifier> {
        Ok(self.0.project().clone().into())
    }

    #[getter]
    fn local_group(&self) -> PyResult<String> {
        Ok(self.0.local_group().to_string())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<ProjectMapping> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<ProjectMapping> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &ProjectMapping, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }
}

impl From<grammar::ProjectMapping> for ProjectMapping {
    fn from(project_mapping: grammar::ProjectMapping) -> Self {
        ProjectMapping(project_mapping)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DomainPattern(grammar::DomainPattern);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl DomainPattern {
    #[new]
    fn new(pattern: &str) -> PyResult<Self> {
        match grammar::DomainPattern::parse(pattern) {
            Ok(domain_pattern) => Ok(Self(domain_pattern)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.pattern())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<DomainPattern> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<DomainPattern> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_dp) = other.extract::<DomainPattern>() {
            self.0 == other_dp.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.pattern() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare DomainPattern with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.pattern().hash(&mut hasher);
        Ok(hasher.finish())
    }

    #[getter]
    fn pattern(&self) -> PyResult<String> {
        Ok(self.0.pattern())
    }

    fn matches(&self, domain: &str) -> PyResult<bool> {
        Ok(self.0.matches(domain))
    }
}

impl From<grammar::DomainPattern> for DomainPattern {
    fn from(domain_pattern: grammar::DomainPattern) -> Self {
        DomainPattern(domain_pattern)
    }
}

/// Helper enum to accept either a DomainPattern or a string in Python
#[derive(FromPyObject)]
enum DomainPatternOrStr {
    Pattern(DomainPattern),
    Str(String),
}

#[cfg(feature = "generate-stubs")]
impl PyStubType for DomainPatternOrStr {
    fn type_output() -> TypeInfo {
        TypeInfo::builtin("str | DomainPattern")
    }
}

/// Helper enum to accept either an Allocation or a string in Python
#[derive(FromPyObject)]
enum AllocationOrStr {
    Allocation(Allocation),
    Str(String),
}

#[cfg(feature = "generate-stubs")]
impl PyStubType for AllocationOrStr {
    fn type_output() -> TypeInfo {
        TypeInfo::builtin("str | Allocation")
    }
}

impl AllocationOrStr {
    fn into_allocation(self) -> PyResult<grammar::Allocation> {
        match self {
            AllocationOrStr::Allocation(a) => Ok(a.0),
            AllocationOrStr::Str(s) => grammar::Allocation::parse(&s)
                .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }
}

/// One entry in an award's spend profile: the controls on spending from
/// `from_date` until the next entry's date (or the award's end date) - a
/// `minimum`, a `maximum`, both, or neither. Each entry describes only its own
/// period, so one that sets neither means "no controls from this date".
/// OpenPortal carries this between portals; it does not interpret it.
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SpendProfileEntry(grammar::SpendProfileEntry);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl SpendProfileEntry {
    #[new]
    #[pyo3(signature = (from_date, minimum=None, maximum=None))]
    fn new(
        from_date: bradshaw::NaiveDate,
        minimum: Option<AllocationOrStr>,
        maximum: Option<AllocationOrStr>,
    ) -> PyResult<Self> {
        let minimum = minimum.map(|m| m.into_allocation()).transpose()?;
        let maximum = maximum.map(|m| m.into_allocation()).transpose()?;

        grammar::SpendProfileEntry::new(
            &grammar::Date::from_chrono(&from_date),
            minimum.as_ref(),
            maximum.as_ref(),
        )
        .map(Self)
        .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<SpendProfileEntry> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<SpendProfileEntry> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_entry) = other.extract::<SpendProfileEntry>() {
            self.0 == other_entry.0
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare SpendProfileEntry with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    /// The date these controls apply from
    #[getter(from_date)]
    fn applies_from(&self) -> PyResult<bradshaw::NaiveDate> {
        Ok(self.0.from().to_chrono())
    }

    /// The least that should be spent in this period, or `None` for no minimum
    #[getter]
    fn minimum(&self) -> PyResult<Option<Allocation>> {
        Ok(self.0.minimum().cloned().map(|m| m.into()))
    }

    /// The most that may be spent in this period, or `None` for no maximum
    #[getter]
    fn maximum(&self) -> PyResult<Option<Allocation>> {
        Ok(self.0.maximum().cloned().map(|m| m.into()))
    }

    /// True if this entry sets neither a minimum nor a maximum - it ends any
    /// controls from its date
    #[getter]
    fn has_no_controls(&self) -> PyResult<bool> {
        Ok(self.0.has_no_controls())
    }
}

impl From<grammar::SpendProfileEntry> for SpendProfileEntry {
    fn from(entry: grammar::SpendProfileEntry) -> Self {
        SpendProfileEntry(entry)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Link(grammar::Link);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Link {
    #[new]
    fn new() -> PyResult<Self> {
        Ok(Self(grammar::Link::new()))
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Link> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Link> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Link, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    #[getter]
    fn id(&self) -> PyResult<Option<String>> {
        Ok(self.0.id())
    }

    #[setter]
    fn set_id(&mut self, id: &str) -> PyResult<()> {
        self.0.set_id(id);
        Ok(())
    }

    fn clear_id(&mut self) -> PyResult<()> {
        self.0.clear_id();
        Ok(())
    }

    #[getter]
    fn url(&self) -> PyResult<Option<String>> {
        Ok(self.0.url())
    }

    #[setter]
    fn set_url(&mut self, url: &str) -> PyResult<()> {
        self.0
            .set_url(url)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn clear_url(&mut self) -> PyResult<()> {
        self.0.clear_url();
        Ok(())
    }

    fn is_empty(&self) -> PyResult<bool> {
        Ok(self.0.is_empty())
    }
}

impl From<grammar::Link> for Link {
    fn from(link: grammar::Link) -> Self {
        Link(link)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Note(grammar::Note);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Note {
    #[new]
    fn new(author: &str, text: &str) -> PyResult<Self> {
        Ok(Self(grammar::Note::new(author, text)))
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Note> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Note> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Note, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    #[getter]
    fn timestamp<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDateTime>> {
        PyDateTime::from_timestamp(
            py,
            self.0.timestamp().timestamp() as f64,
            PyTzInfo::utc(py).ok().as_deref(),
        )
    }

    #[getter]
    fn author(&self) -> PyResult<String> {
        Ok(self.0.author().to_string())
    }

    #[getter]
    fn text(&self) -> PyResult<String> {
        Ok(self.0.text().to_string())
    }
}

impl From<grammar::Note> for Note {
    fn from(note: grammar::Note) -> Self {
        Note(note)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProjectTemplate(grammar::ProjectTemplate);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl ProjectTemplate {
    #[new]
    fn new(class: &str) -> PyResult<Self> {
        match grammar::ProjectTemplate::parse(class) {
            Ok(project_class) => Ok(Self(project_class)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<ProjectTemplate> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<ProjectTemplate> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_pt) = other.extract::<ProjectTemplate>() {
            self.0 == other_pt.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare ProjectTemplate with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.to_string().hash(&mut hasher);
        Ok(hasher.finish())
    }
}

impl From<grammar::ProjectTemplate> for ProjectTemplate {
    fn from(project_class: grammar::ProjectTemplate) -> Self {
        ProjectTemplate(project_class)
    }
}

/// Controls whether the receiving portal may independently modify project
/// membership or roles.  Access via `award.can_change_membership()` /
/// `award.can_change_roles()` rather than comparing enum values directly.
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass_enum)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, PartialEq)]
enum MembershipControl {
    /// Receiving portal may add/remove members and change roles (default).
    Open,
    /// Receiving portal may add/remove members; roles are fixed by sender.
    MembersOnly,
    /// Receiving portal may change roles of existing members; membership is
    /// fixed by sender.
    RolesOnly,
    /// Receiving portal must not change membership or roles.
    Locked,
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl MembershipControl {
    /// Returns `true` if the receiving portal may add or remove members.
    fn can_change_membership(&self) -> bool {
        matches!(self, Self::Open | Self::MembersOnly)
    }

    /// Returns `true` if the receiving portal may change the role of a member.
    fn can_change_roles(&self) -> bool {
        matches!(self, Self::Open | Self::RolesOnly)
    }

    fn __str__(&self) -> &str {
        match self {
            Self::Open => "open",
            Self::MembersOnly => "members_only",
            Self::RolesOnly => "roles_only",
            Self::Locked => "locked",
        }
    }

    fn __repr__(&self) -> String {
        format!(
            "MembershipControl.{}",
            match self {
                Self::Open => "Open",
                Self::MembersOnly => "MembersOnly",
                Self::RolesOnly => "RolesOnly",
                Self::Locked => "Locked",
            }
        )
    }

    #[staticmethod]
    fn from_string(s: &str) -> PyResult<Self> {
        match s {
            "open" => Ok(Self::Open),
            "members_only" => Ok(Self::MembersOnly),
            "roles_only" => Ok(Self::RolesOnly),
            "locked" => Ok(Self::Locked),
            _ => Err(PyErr::new::<PyOSError, _>(format!(
                "Unknown MembershipControl value: '{}'. Expected one of: open, members_only, roles_only, locked",
                s
            ))),
        }
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_mc) = other.extract::<MembershipControl>() {
            self == &other_mc
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.__str__() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare MembershipControl with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn __hash__(&self) -> u64 {
        match self {
            Self::Open => 0,
            Self::MembersOnly => 1,
            Self::RolesOnly => 2,
            Self::Locked => 3,
        }
    }
}

impl From<grammar::MembershipControl> for MembershipControl {
    fn from(mc: grammar::MembershipControl) -> Self {
        match mc {
            grammar::MembershipControl::Open => Self::Open,
            grammar::MembershipControl::MembersOnly => Self::MembersOnly,
            grammar::MembershipControl::RolesOnly => Self::RolesOnly,
            grammar::MembershipControl::Locked => Self::Locked,
        }
    }
}

impl From<MembershipControl> for grammar::MembershipControl {
    fn from(mc: MembershipControl) -> Self {
        match mc {
            MembershipControl::Open => Self::Open,
            MembershipControl::MembersOnly => Self::MembersOnly,
            MembershipControl::RolesOnly => Self::RolesOnly,
            MembershipControl::Locked => Self::Locked,
        }
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AwardDetails(grammar::AwardDetails);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl AwardDetails {
    /// Construct an `AwardDetails`, optionally from JSON.
    ///
    /// `AwardDetails()` gives an empty one to fill in with the setters, which is
    /// what code building an award from scratch wants. `AwardDetails(json)`
    /// parses the supplied JSON, as it always has - the default argument is
    /// exactly the empty object that produces an empty award, so no existing
    /// caller changes behaviour.
    #[new]
    #[pyo3(signature = (details = "{}"))]
    fn new(details: &str) -> PyResult<Self> {
        match grammar::AwardDetails::parse(details) {
            Ok(project_details) => Ok(Self(project_details)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn to_json(&self) -> PyResult<String> {
        Ok(self.0.to_json())
    }

    #[staticmethod]
    fn from_json(json: &str) -> PyResult<Self> {
        match grammar::AwardDetails::from_json(json) {
            Ok(project_details) => Ok(Self(project_details)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<AwardDetails> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<AwardDetails> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &AwardDetails, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    #[getter]
    fn name(&self) -> PyResult<Option<String>> {
        Ok(self.0.name())
    }

    #[setter]
    fn set_name(&mut self, name: Option<&str>) -> PyResult<()> {
        match name {
            Some(n) => self.0.set_name(n),
            None => self.0.clear_name(),
        }
        Ok(())
    }

    fn clear_name(&mut self) -> PyResult<()> {
        self.0.clear_name();
        Ok(())
    }

    #[getter]
    fn project_template(&self) -> PyResult<Option<ProjectTemplate>> {
        Ok(self.0.template().map(|pc| pc.into()))
    }

    #[setter]
    fn set_project_template(&mut self, template: Option<ProjectTemplate>) -> PyResult<()> {
        match template {
            Some(t) => self.0.set_template(t.0),
            None => self.0.clear_template(),
        }
        Ok(())
    }

    fn clear_project_template(&mut self) -> PyResult<()> {
        self.0.clear_template();
        Ok(())
    }

    #[getter]
    fn key(&self) -> PyResult<Option<String>> {
        Ok(self.0.key())
    }

    #[setter]
    fn set_key(&mut self, key: Option<&str>) -> PyResult<()> {
        match key {
            Some(k) => self.0.set_key(k),
            None => self.0.clear_key(),
        }
        Ok(())
    }

    fn clear_key(&mut self) -> PyResult<()> {
        self.0.clear_key();
        Ok(())
    }

    #[getter]
    fn description(&self) -> PyResult<Option<String>> {
        Ok(self.0.description())
    }

    #[setter]
    fn set_description(&mut self, description: Option<&str>) -> PyResult<()> {
        match description {
            Some(d) => self.0.set_description(d),
            None => self.0.clear_description(),
        }
        Ok(())
    }

    fn clear_description(&mut self) -> PyResult<()> {
        self.0.clear_description();
        Ok(())
    }

    #[getter]
    fn members(&self) -> PyResult<Option<std::collections::BTreeMap<String, String>>> {
        Ok(self.0.members())
    }

    #[setter]
    fn set_members(
        &mut self,
        members: Option<std::collections::BTreeMap<String, String>>,
    ) -> PyResult<()> {
        match members {
            Some(m) => self
                .0
                .set_members(m)
                .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e))),
            None => {
                self.0.clear_members();
                Ok(())
            }
        }
    }

    fn clear_members(&mut self) -> PyResult<()> {
        self.0.clear_members();
        Ok(())
    }

    fn add_member(&mut self, username: &str, role: &str) -> PyResult<()> {
        self.0
            .add_member(username, role)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn add_members(&mut self, members: std::collections::BTreeMap<String, String>) -> PyResult<()> {
        self.0
            .add_members(members)
            .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))
    }

    fn remove_member(&mut self, username: &str) -> PyResult<()> {
        self.0.remove_member(username);
        Ok(())
    }

    #[getter]
    fn start_date(&self) -> PyResult<Option<bradshaw::NaiveDate>> {
        Ok(self.0.start_date().map(|date| date.to_chrono()))
    }

    #[setter]
    fn set_start_date(&mut self, start_date: Option<bradshaw::NaiveDate>) -> PyResult<()> {
        if let Some(date) = start_date {
            self.0.set_start_date(grammar::Date::from_chrono(&date));
        } else {
            self.0.clear_start_date();
        }
        Ok(())
    }

    fn clear_start_date(&mut self) -> PyResult<()> {
        self.0.clear_start_date();
        Ok(())
    }

    #[getter]
    fn end_date(&self) -> PyResult<Option<bradshaw::NaiveDate>> {
        Ok(self.0.end_date().map(|date| date.to_chrono()))
    }

    #[setter]
    fn set_end_date(&mut self, end_date: Option<bradshaw::NaiveDate>) -> PyResult<()> {
        if let Some(date) = end_date {
            self.0.set_end_date(grammar::Date::from_chrono(&date));
        } else {
            self.0.clear_end_date();
        }
        Ok(())
    }

    fn clear_end_date(&mut self) -> PyResult<()> {
        self.0.clear_end_date();
        Ok(())
    }

    #[getter]
    fn allocation(&self) -> PyResult<Option<Allocation>> {
        Ok(self.0.allocation().map(|allocation| allocation.into()))
    }

    #[setter]
    fn set_allocation(&mut self, allocation: Option<Allocation>) -> PyResult<()> {
        if let Some(allocation) = allocation {
            self.0.set_allocation(allocation.0);
        } else {
            self.0.clear_allocation();
        }
        Ok(())
    }

    fn clear_allocation(&mut self) -> PyResult<()> {
        self.0.clear_allocation();
        Ok(())
    }

    #[getter]
    fn breakdown(&self) -> PyResult<std::collections::BTreeMap<String, String>> {
        Ok(self.0.breakdown().clone())
    }

    #[setter]
    fn set_breakdown(
        &mut self,
        breakdown: std::collections::BTreeMap<String, String>,
    ) -> PyResult<()> {
        self.0.set_breakdown(breakdown);
        Ok(())
    }

    fn set_breakdown_entry(&mut self, key: &str, value: &str) -> PyResult<()> {
        self.0.set_breakdown_entry(key, value);
        Ok(())
    }

    fn remove_breakdown_entry(&mut self, key: &str) -> PyResult<()> {
        self.0.remove_breakdown_entry(key);
        Ok(())
    }

    fn clear_breakdown(&mut self) -> PyResult<()> {
        self.0.clear_breakdown();
        Ok(())
    }

    #[getter]
    fn award(&self) -> PyResult<Option<Link>> {
        Ok(self.0.award().map(Into::into))
    }

    #[setter]
    fn set_award(&mut self, link: Option<Link>) -> PyResult<()> {
        match link {
            Some(l) => self.0.set_award(l.0),
            None => self.0.clear_award(),
        }
        Ok(())
    }

    fn clear_award(&mut self) -> PyResult<()> {
        self.0.clear_award();
        Ok(())
    }

    #[getter]
    fn call(&self) -> PyResult<Option<Link>> {
        Ok(self.0.call().map(Into::into))
    }

    #[setter]
    fn set_call(&mut self, link: Option<Link>) -> PyResult<()> {
        match link {
            Some(l) => self.0.set_call(l.0),
            None => self.0.clear_call(),
        }
        Ok(())
    }

    fn clear_call(&mut self) -> PyResult<()> {
        self.0.clear_call();
        Ok(())
    }

    #[getter]
    fn project_link(&self) -> PyResult<Option<Link>> {
        Ok(self.0.project_link().map(Into::into))
    }

    #[setter]
    fn set_project_link(&mut self, link: Option<Link>) -> PyResult<()> {
        match link {
            Some(l) => self.0.set_project_link(l.0),
            None => self.0.clear_project_link(),
        }
        Ok(())
    }

    fn clear_project_link(&mut self) -> PyResult<()> {
        self.0.clear_project_link();
        Ok(())
    }

    #[getter]
    fn renewal(&self) -> PyResult<Option<Link>> {
        Ok(self.0.renewal().map(Into::into))
    }

    #[setter]
    fn set_renewal(&mut self, link: Option<Link>) -> PyResult<()> {
        match link {
            Some(l) => self.0.set_renewal(l.0),
            None => self.0.clear_renewal(),
        }
        Ok(())
    }

    fn clear_renewal(&mut self) -> PyResult<()> {
        self.0.clear_renewal();
        Ok(())
    }

    #[getter]
    fn notes(&self) -> PyResult<Vec<Note>> {
        Ok(self.0.notes().iter().cloned().map(Into::into).collect())
    }

    fn add_note(&mut self, note: Note) -> PyResult<()> {
        self.0.add_note(note.0);
        Ok(())
    }

    fn clear_notes(&mut self) -> PyResult<()> {
        self.0.clear_notes();
        Ok(())
    }

    #[getter]
    fn earliest_approve<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDateTime>>> {
        match self.0.earliest_approve() {
            Some(dt) => Ok(Some(PyDateTime::from_timestamp(
                py,
                dt.timestamp() as f64,
                PyTzInfo::utc(py).ok().as_deref(),
            )?)),
            None => Ok(None),
        }
    }

    #[setter]
    fn set_earliest_approve(
        &mut self,
        dt: Option<bradshaw::DateTime<bradshaw::Utc>>,
    ) -> PyResult<()> {
        match dt {
            Some(dt) => self.0.set_earliest_approve(dt),
            None => self.0.clear_earliest_approve(),
        }
        Ok(())
    }

    fn clear_earliest_approve(&mut self) -> PyResult<()> {
        self.0.clear_earliest_approve();
        Ok(())
    }

    /// Returns the effective membership control policy.
    /// Absent field is treated as `MembershipControl.Open`.
    #[getter]
    fn membership_control(&self) -> MembershipControl {
        MembershipControl::from(self.0.membership_control())
    }

    #[setter]
    fn set_membership_control(&mut self, control: MembershipControl) {
        self.0
            .set_membership_control(Some(grammar::MembershipControl::from(control)));
    }

    fn clear_membership_control(&mut self) {
        self.0.clear_membership_control();
    }

    /// Returns `true` if the receiving portal may add or remove members.
    fn can_change_membership(&self) -> bool {
        self.0.can_change_membership()
    }

    /// Returns `true` if the receiving portal may change the role of a member.
    fn can_change_roles(&self) -> bool {
        self.0.can_change_roles()
    }

    #[getter]
    fn allowed_domains(&self) -> PyResult<Option<Vec<DomainPattern>>> {
        Ok(self
            .0
            .allowed_domains()
            .map(|domains| domains.iter().map(|d| d.clone().into()).collect()))
    }

    fn add_allowed_domain(&mut self, domain: DomainPatternOrStr) -> PyResult<()> {
        let domain_pattern = match domain {
            DomainPatternOrStr::Pattern(p) => p.0,
            DomainPatternOrStr::Str(s) => grammar::DomainPattern::parse(&s)
                .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e)))?,
        };
        self.0.add_allowed_domain(domain_pattern);
        Ok(())
    }

    #[setter]
    fn set_allowed_domains(&mut self, domains: Option<Vec<DomainPatternOrStr>>) -> PyResult<()> {
        if let Some(domains) = domains {
            let parsed_domains: Result<Vec<grammar::DomainPattern>, PyErr> = domains
                .into_iter()
                .map(|d| match d {
                    DomainPatternOrStr::Pattern(p) => Ok(p.0),
                    DomainPatternOrStr::Str(s) => grammar::DomainPattern::parse(&s)
                        .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e))),
                })
                .collect();
            self.0.set_allowed_domains(parsed_domains?);
        } else {
            self.0.clear_allowed_domains();
        }
        Ok(())
    }

    fn clear_allowed_domains(&mut self) -> PyResult<()> {
        self.0.clear_allowed_domains();
        Ok(())
    }

    /// The spend profile, sorted by date. `None` if there is none; an empty
    /// list if it has been explicitly removed.
    #[getter]
    fn spend_profile(&self) -> PyResult<Option<Vec<SpendProfileEntry>>> {
        Ok(self
            .0
            .spend_profile()
            .map(|entries| entries.into_iter().map(|e| e.into()).collect()))
    }

    /// Set the spend profile. Entries are sorted by date, and two entries
    /// with the same date are refused. `[]` explicitly removes a profile;
    /// `None` forgets it, so the field is absent on the wire.
    #[setter]
    fn set_spend_profile(&mut self, entries: Option<Vec<SpendProfileEntry>>) -> PyResult<()> {
        match entries {
            Some(entries) => self
                .0
                .set_spend_profile(entries.into_iter().map(|e| e.0).collect())
                .map_err(|e| PyErr::new::<PyOSError, _>(format!("{:?}", e))),
            None => {
                self.0.clear_spend_profile();
                Ok(())
            }
        }
    }

    fn clear_spend_profile(&mut self) -> PyResult<()> {
        self.0.clear_spend_profile();
        Ok(())
    }

    fn is_domain_allowed(&self, domain: &str) -> PyResult<bool> {
        Ok(self.0.is_domain_allowed(domain))
    }

    fn is_email_allowed(&self, email: &str) -> PyResult<bool> {
        Ok(self.0.is_email_allowed(email))
    }

    fn merge(&self, other: &AwardDetails) -> PyResult<AwardDetails> {
        match self.0.merge(&other.0) {
            Ok(merged) => Ok(merged.into()),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }
}

impl From<grammar::ProjectDetails> for AwardDetails {
    fn from(project_details: grammar::ProjectDetails) -> Self {
        AwardDetails(project_details)
    }
}

///
/// Run the passed command on the OpenPortal system.
/// This will return a Job object that can be used to query the
/// status of the job and get the results.
///
/// By default, this will not wait for the job to finish. If you
/// want to wait for the job to finish, pass a maximum number of
/// milliseconds to wait as 'max_ms', or a negative number if you want
/// to wait indefinitely.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
#[pyo3(signature = (command, max_ms=0))]
fn run(command: String, max_ms: i64) -> PyResult<Job> {
    let mut job: Job = match call_post::<job::Job<greatwestern::Hpc>>(
        "run",
        serde_json::json!({"command": command}),
    ) {
        Ok(response) => response.into(),
        Err(e) => return Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    };

    job.update()?;

    if max_ms != 0 {
        match job.wait(max_ms) {
            Ok(_) => Ok(job),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    } else {
        Ok(job)
    }
}

/// A fire-and-forget notification received from the OpenPortal network.
///
/// Construct from the JSON body posted to `notification_url`:
///   `n = Notification.from_json(request.body)`
///
/// Or parse from the canonical string format:
///   `n = Notification.parse("portal.clusters.shared user_added chris.p.portal")`
#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification(mod_notification::Notification<greatwestern::Hpc>);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Notification {
    #[new]
    fn new(command: &str) -> PyResult<Self> {
        match mod_notification::Notification::<greatwestern::Hpc>::parse(command) {
            Ok(n) => Ok(Self(n)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    /// Parse from a `"<destination> <event> [<args>]"` string.
    #[staticmethod]
    fn parse(command: &str) -> PyResult<Self> {
        match mod_notification::Notification::<greatwestern::Hpc>::parse(command) {
            Ok(n) => Ok(Self(n)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    /// Deserialise from the JSON body posted to `notification_url`.
    #[staticmethod]
    fn from_json(json: &str) -> PyResult<Self> {
        match serde_json::from_str::<mod_notification::Notification<greatwestern::Hpc>>(json) {
            Ok(n) => Ok(Self(n)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    /// Serialise to a JSON string.
    fn to_json(&self) -> PyResult<String> {
        match serde_json::to_string(&self.0) {
            Ok(s) => Ok(s),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    /// UUID of this notification (string form). For logging only — not stored anywhere.
    #[getter]
    fn id(&self) -> PyResult<String> {
        Ok(self.0.id().to_string())
    }

    /// Dot-separated destination path, e.g. `"portal.clusters.shared"`.
    #[getter]
    fn destination(&self) -> PyResult<String> {
        Ok(self.0.destination().to_string())
    }

    /// Full event string including all arguments, e.g. `"user_added chris.p.portal"`.
    #[getter]
    fn event(&self) -> PyResult<String> {
        Ok(self.0.event().to_string())
    }

    /// The event keyword alone, e.g. `"user_added"`. Use this for dispatch.
    #[getter]
    fn event_type(&self) -> PyResult<String> {
        let s = self.0.event().to_string();
        Ok(match s.split_once(' ') {
            Some((typ, _)) => typ.to_string(),
            None => s,
        })
    }

    /// Everything after the event keyword, e.g. `"chris.p.portal"`.
    /// Empty string if the event carries no arguments.
    #[getter]
    fn event_argument(&self) -> PyResult<String> {
        let s = self.0.event().to_string();
        Ok(match s.split_once(' ') {
            Some((_, rest)) => rest.to_string(),
            None => String::new(),
        })
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        self.__str__()
    }

    fn __copy__(&self) -> PyResult<Notification> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Notification> {
        Ok(self.clone())
    }
}

impl From<mod_notification::Notification<greatwestern::Hpc>> for Notification {
    fn from(n: mod_notification::Notification<greatwestern::Hpc>) -> Self {
        Notification(n)
    }
}

///
/// Send a fire-and-forget notification into the OpenPortal network.
/// The command string has the same format as a notification:
///   `<destination> <event> [<argument>]`
/// e.g. `brics.aip1.clusters.shared user_added chris.project.brics`
///
/// Returns immediately — no result or acknowledgement is ever received back.
/// Raises an error only if the notification could not be handed off to the
/// bridge (e.g. malformed command, bridge unreachable).
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn notify(command: String) -> PyResult<()> {
    match call_post::<serde_json::Value>("notify", serde_json::json!({"command": command})) {
        Ok(_) => Ok(()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Get the status of the passed job on the OpenPortal System
/// This will return the job updated to the latest version.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn status(job: Job) -> PyResult<Job> {
    match call_post::<job::Job<greatwestern::Hpc>>(
        "status",
        serde_json::json!({"job": job.0.id().to_string()}),
    ) {
        Ok(response) => Ok(response.into()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Return the Job with the specified ID. Raises an error if the
/// job does not exist.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn get(py: Python<'_>, job_id: Py<PyAny>) -> PyResult<Job> {
    let job_id = match job_id.extract::<Uuid>(py) {
        Ok(uid) => uid.to_string()?,
        Err(_) => match job_id.extract::<String>(py) {
            Ok(uid) => uid,
            Err(_) => {
                return Err(PyErr::new::<PyOSError, _>(
                    "Job ID must be a string or a Uuid",
                ))
            }
        },
    };

    match call_post::<job::Job<greatwestern::Hpc>>("status", serde_json::json!({"job": job_id})) {
        Ok(response) => Ok(response.into()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Fetch all of the jobs that OpenPortal has passed back to us
/// to run
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn fetch_jobs() -> PyResult<Vec<Job>> {
    match call_get::<Vec<job::Job<greatwestern::Hpc>>>("fetch_jobs") {
        Ok(response) => Ok(response.into_iter().map(|j| j.into()).collect()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn fetch_job(py: Python<'_>, job_id: Py<PyAny>) -> PyResult<Job> {
    let uid: uuid::Uuid = match job_id.extract::<Uuid>(py) {
        Ok(uid) => uid.0,
        Err(_) => match job_id.extract::<Job>(py) {
            Ok(job) => job.0.id(),
            Err(_) => match job_id.extract::<String>(py) {
                Ok(uid) => uuid::Uuid::parse_str(&uid)
                    .map_err(|_| PyErr::new::<PyOSError, _>("Job ID must be a string or a Uuid"))?,
                Err(_) => {
                    return Err(PyErr::new::<PyOSError, _>(
                        "Job ID must be a string or a Uuid",
                    ))
                }
            },
        },
    };

    match call_post::<job::Job<greatwestern::Hpc>>("fetch_job", serde_json::json!(uid)) {
        Ok(response) => Ok(response.into()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Fetch a pending notification from the bridge by UUID.
///
/// Called after the bridge signals your `notification_url` endpoint with
/// `GET <notification_url>?notification_id=<uuid>`. Pass the UUID (as a
/// string, a `Uuid`, or an existing `Notification`) to retrieve the full
/// `Notification` object so you can inspect its `event` and `destination`.
///
/// Raises `OSError` if the UUID is not found (already removed or never stored).
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn fetch_notification(py: Python<'_>, notification_id: Py<PyAny>) -> PyResult<Notification> {
    let uid: uuid::Uuid = match notification_id.extract::<Uuid>(py) {
        Ok(uid) => uid.0,
        Err(_) => match notification_id.extract::<Notification>(py) {
            Ok(n) => n.0.id(),
            Err(_) => match notification_id.extract::<String>(py) {
                Ok(uid) => uuid::Uuid::parse_str(&uid).map_err(|_| {
                    PyErr::new::<PyOSError, _>("Notification ID must be a string or a Uuid")
                })?,
                Err(_) => {
                    return Err(PyErr::new::<PyOSError, _>(
                        "Notification ID must be a string or a Uuid",
                    ))
                }
            },
        },
    };

    match call_post::<mod_notification::Notification<greatwestern::Hpc>>(
        "fetch_notification",
        serde_json::json!(uid),
    ) {
        Ok(response) => Ok(response.into()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn add_offerings(offerings: Vec<Destination>) -> PyResult<Vec<Destination>> {
    let offerings: Vec<destination::Destination> = offerings.into_iter().map(|d| d.0).collect();

    match call_post::<destination::Destinations>(
        "add_offerings",
        serde_json::json!(destination::Destinations::new(&offerings)),
    ) {
        Ok(offerings) => Ok(offerings.iter().map(|d| d.clone().into()).collect()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn remove_offerings(offerings: Vec<Destination>) -> PyResult<Vec<Destination>> {
    let offerings: Vec<destination::Destination> = offerings.into_iter().map(|d| d.0).collect();

    match call_post::<destination::Destinations>(
        "remove_offerings",
        serde_json::json!(destination::Destinations::new(&offerings)),
    ) {
        Ok(offerings) => Ok(offerings.iter().map(|d| d.clone().into()).collect()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn get_offerings() -> PyResult<Vec<Destination>> {
    match call_get::<Vec<destination::Destination>>("get_offerings") {
        Ok(offerings) => Ok(offerings.iter().map(|d| d.clone().into()).collect()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn sync_offerings(offerings: Vec<Destination>) -> PyResult<Vec<Destination>> {
    let offerings: Vec<destination::Destination> = offerings.into_iter().map(|d| d.0).collect();

    match call_post::<destination::Destinations>(
        "sync_offerings",
        serde_json::json!(destination::Destinations::new(&offerings)),
    ) {
        Ok(offerings) => Ok(offerings.iter().map(|d| d.clone().into()).collect()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

// ============================================================================
// Storage type wrappers
// ============================================================================

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StorageSize(greatwestern::storage::StorageSize);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl StorageSize {
    #[new]
    fn new(bytes: u64) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageSize::from_bytes(bytes)))
    }

    #[staticmethod]
    fn from_bytes(bytes: u64) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageSize::from_bytes(bytes)))
    }

    #[staticmethod]
    fn from_kilobytes(kb: f64) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageSize::from_kilobytes(kb)))
    }

    #[staticmethod]
    fn from_megabytes(mb: f64) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageSize::from_megabytes(mb)))
    }

    #[staticmethod]
    fn from_gigabytes(gb: f64) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageSize::from_gigabytes(gb)))
    }

    #[staticmethod]
    fn from_terabytes(tb: f64) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageSize::from_terabytes(tb)))
    }

    #[staticmethod]
    fn from_petabytes(pb: f64) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageSize::from_petabytes(pb)))
    }

    #[staticmethod]
    fn parse(s: &str) -> PyResult<Self> {
        match greatwestern::storage::StorageSize::parse(s) {
            Ok(size) => Ok(Self(size)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __copy__(&self) -> PyResult<StorageSize> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<StorageSize> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &StorageSize, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            CompareOp::Lt => Ok(self.0.as_bytes() < other.0.as_bytes()),
            CompareOp::Le => Ok(self.0.as_bytes() <= other.0.as_bytes()),
            CompareOp::Gt => Ok(self.0.as_bytes() > other.0.as_bytes()),
            CompareOp::Ge => Ok(self.0.as_bytes() >= other.0.as_bytes()),
        }
    }

    #[getter]
    fn bytes(&self) -> PyResult<u64> {
        Ok(self.0.as_bytes())
    }

    #[setter]
    fn set_bytes(&mut self, bytes: u64) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageSize::from_bytes(bytes);
        Ok(())
    }

    #[getter]
    fn kilobytes(&self) -> PyResult<f64> {
        Ok(self.0.as_kilobytes())
    }

    #[setter]
    fn set_kilobytes(&mut self, kb: f64) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageSize::from_kilobytes(kb);
        Ok(())
    }

    #[getter]
    fn megabytes(&self) -> PyResult<f64> {
        Ok(self.0.as_megabytes())
    }

    #[setter]
    fn set_megabytes(&mut self, mb: f64) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageSize::from_megabytes(mb);
        Ok(())
    }

    #[getter]
    fn gigabytes(&self) -> PyResult<f64> {
        Ok(self.0.as_gigabytes())
    }

    #[setter]
    fn set_gigabytes(&mut self, gb: f64) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageSize::from_gigabytes(gb);
        Ok(())
    }

    #[getter]
    fn terabytes(&self) -> PyResult<f64> {
        Ok(self.0.as_terabytes())
    }

    #[setter]
    fn set_terabytes(&mut self, tb: f64) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageSize::from_terabytes(tb);
        Ok(())
    }

    #[getter]
    fn petabytes(&self) -> PyResult<f64> {
        Ok(self.0.as_petabytes())
    }

    #[setter]
    fn set_petabytes(&mut self, pb: f64) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageSize::from_petabytes(pb);
        Ok(())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        Ok(format!("StorageSize(\"{}\")", self.0))
    }
}

impl From<greatwestern::storage::StorageSize> for StorageSize {
    fn from(size: greatwestern::storage::StorageSize) -> Self {
        StorageSize(size)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StorageUsage(greatwestern::storage::StorageUsage);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl StorageUsage {
    #[new]
    fn new(size: &StorageSize) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::StorageUsage::new(size.0)))
    }

    fn __copy__(&self) -> PyResult<StorageUsage> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<StorageUsage> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &StorageUsage, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            CompareOp::Lt => Ok(self.0.as_bytes() < other.0.as_bytes()),
            CompareOp::Le => Ok(self.0.as_bytes() <= other.0.as_bytes()),
            CompareOp::Gt => Ok(self.0.as_bytes() > other.0.as_bytes()),
            CompareOp::Ge => Ok(self.0.as_bytes() >= other.0.as_bytes()),
        }
    }

    #[getter]
    fn size(&self) -> PyResult<StorageSize> {
        Ok(StorageSize(self.0.into_size()))
    }

    #[setter]
    fn set_size(&mut self, size: &StorageSize) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageUsage::new(size.0);
        Ok(())
    }

    #[getter]
    fn bytes(&self) -> PyResult<u64> {
        Ok(self.0.as_bytes())
    }

    #[setter]
    fn set_bytes(&mut self, bytes: u64) -> PyResult<()> {
        self.0 = greatwestern::storage::StorageUsage::new(
            greatwestern::storage::StorageSize::from_bytes(bytes),
        );
        Ok(())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        Ok(format!("StorageUsage(\"{}\")", self.0))
    }
}

impl From<greatwestern::storage::StorageUsage> for StorageUsage {
    fn from(usage: greatwestern::storage::StorageUsage) -> Self {
        StorageUsage(usage)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct QuotaLimit(greatwestern::storage::QuotaLimit);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl QuotaLimit {
    #[staticmethod]
    fn limited(size: &StorageSize) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::QuotaLimit::Limited(size.0)))
    }

    #[staticmethod]
    fn unlimited() -> PyResult<Self> {
        Ok(Self(greatwestern::storage::QuotaLimit::Unlimited))
    }

    #[staticmethod]
    fn parse(s: &str) -> PyResult<Self> {
        match greatwestern::storage::QuotaLimit::parse(s) {
            Ok(limit) => Ok(Self(limit)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __copy__(&self) -> PyResult<QuotaLimit> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<QuotaLimit> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_limit) = other.extract::<QuotaLimit>() {
            self.0 == other_limit.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare QuotaLimit with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    fn is_unlimited(&self) -> PyResult<bool> {
        Ok(self.0.is_unlimited())
    }

    fn is_limited(&self) -> PyResult<bool> {
        Ok(self.0.is_limited())
    }

    #[getter]
    fn size(&self) -> PyResult<Option<StorageSize>> {
        Ok(self.0.size().map(|s| s.into()))
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        Ok(format!("QuotaLimit(\"{}\")", self.0))
    }
}

impl From<greatwestern::storage::QuotaLimit> for QuotaLimit {
    fn from(limit: greatwestern::storage::QuotaLimit) -> Self {
        QuotaLimit(limit)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Quota(greatwestern::storage::Quota);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Quota {
    #[staticmethod]
    fn limited(limit: &StorageSize) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::Quota::limited(limit.0)))
    }

    #[staticmethod]
    fn unlimited() -> PyResult<Self> {
        Ok(Self(greatwestern::storage::Quota::unlimited()))
    }

    #[staticmethod]
    fn with_usage(limit: &QuotaLimit, usage: &StorageUsage) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::Quota::with_usage(
            limit.0.clone(),
            usage.0,
        )))
    }

    #[staticmethod]
    fn parse(s: &str) -> PyResult<Self> {
        match greatwestern::storage::Quota::parse(s) {
            Ok(quota) => Ok(Self(quota)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __copy__(&self) -> PyResult<Quota> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Quota> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Quota, op: CompareOp) -> PyResult<bool> {
        match op {
            CompareOp::Eq => Ok(self.0 == other.0),
            CompareOp::Ne => Ok(self.0 != other.0),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    #[getter]
    fn limit(&self) -> PyResult<QuotaLimit> {
        Ok(QuotaLimit(self.0.limit().clone()))
    }

    #[setter]
    fn set_limit(&mut self, limit: &QuotaLimit) -> PyResult<()> {
        self.0.set_limit(limit.0.clone());
        Ok(())
    }

    #[getter]
    fn usage(&self) -> PyResult<Option<StorageUsage>> {
        Ok(self.0.usage().map(|u| u.into()))
    }

    #[setter]
    fn set_usage(&mut self, usage: &StorageUsage) -> PyResult<()> {
        self.0.set_usage(usage.0);
        Ok(())
    }

    fn is_unlimited(&self) -> PyResult<bool> {
        Ok(self.0.is_unlimited())
    }

    fn is_over_quota(&self) -> PyResult<bool> {
        Ok(self.0.is_over_quota())
    }

    fn percentage_used(&self) -> PyResult<Option<f64>> {
        Ok(self.0.percentage_used())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        Ok(format!("Quota(\"{}\")", self.0))
    }
}

impl From<greatwestern::storage::Quota> for Quota {
    fn from(quota: greatwestern::storage::Quota) -> Self {
        Quota(quota)
    }
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyclass)]
#[pyclass(module = "openportal")]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Volume(greatwestern::storage::Volume);

#[cfg_attr(feature = "generate-stubs", gen_stub_pymethods)]
#[pymethods]
impl Volume {
    #[new]
    fn new(name: &str) -> PyResult<Self> {
        Ok(Self(greatwestern::storage::Volume::new(name)))
    }

    #[staticmethod]
    fn parse(s: &str) -> PyResult<Self> {
        match greatwestern::storage::Volume::parse(s) {
            Ok(volume) => Ok(Self(volume)),
            Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
        }
    }

    fn __copy__(&self) -> PyResult<Volume> {
        Ok(self.clone())
    }

    fn __deepcopy__(&self, _memo: Py<PyAny>) -> PyResult<Volume> {
        Ok(self.clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> PyResult<bool> {
        let equal = if let Ok(other_vol) = other.extract::<Volume>() {
            self.0 == other_vol.0
        } else if let Ok(other_str) = other.extract::<&str>() {
            self.0.to_string() == other_str
        } else {
            return Err(PyErr::new::<PyOSError, _>(
                "Cannot compare Volume with this type",
            ));
        };
        match op {
            CompareOp::Eq => Ok(equal),
            CompareOp::Ne => Ok(!equal),
            _ => Err(PyErr::new::<PyOSError, _>("Invalid comparison operator")),
        }
    }

    #[getter]
    fn name(&self) -> PyResult<String> {
        Ok(self.0.name().to_string())
    }

    fn __str__(&self) -> PyResult<String> {
        Ok(self.0.to_string())
    }

    fn __repr__(&self) -> PyResult<String> {
        Ok(format!("Volume(\"{}\")", self.0))
    }

    fn __hash__(&self) -> PyResult<u64> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.0.hash(&mut hasher);
        Ok(hasher.finish())
    }
}

impl From<greatwestern::storage::Volume> for Volume {
    fn from(volume: greatwestern::storage::Volume) -> Self {
        Volume(volume)
    }
}

///
/// Build the typed exception described by an OpenPortal error message.
///
/// Accepts either the raw form the portal agent produces
/// (`"RuntimeError{ManagedProjectPendingError: ...}"`) or the inner
/// `"<ClassName>: <message>"` on its own, and returns an instance of the
/// matching class. A message with no recognised class becomes an
/// `OpenPortalOtherError` carrying the whole text.
///
#[pyfunction]
fn error_from_message(py: Python<'_>, message: &str) -> PyResult<Py<PyAny>> {
    Ok(errors::to_pyerr(message).into_value(py).into_any())
}

#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn get_portal() -> PyResult<PortalIdentifier> {
    match call_get::<portal_identifier::PortalIdentifier>("get_portal") {
        Ok(portal) => Ok(portal.into()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

///
/// Send back the result of us running a job that was passed to us by
/// OpenPortal.
///
#[cfg_attr(feature = "generate-stubs", gen_stub_pyfunction)]
#[pyfunction]
fn send_result(job: Job) -> PyResult<()> {
    match call_post::<Health>("send_result", serde_json::json!(job.0)) {
        Ok(_) => Ok(()),
        Err(e) => Err(PyErr::new::<PyOSError, _>(format!("{:?}", e))),
    }
}

#[pymodule]
fn openportal(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(add_offerings, m)?)?;
    m.add_function(wrap_pyfunction!(load_config, m)?)?;
    m.add_function(wrap_pyfunction!(fetch_job, m)?)?;
    m.add_function(wrap_pyfunction!(fetch_jobs, m)?)?;
    m.add_function(wrap_pyfunction!(fetch_notification, m)?)?;
    m.add_function(wrap_pyfunction!(get, m)?)?;
    m.add_function(wrap_pyfunction!(get_offerings, m)?)?;
    m.add_function(wrap_pyfunction!(error_from_message, m)?)?;
    m.add_function(wrap_pyfunction!(get_portal, m)?)?;
    m.add_function(wrap_pyfunction!(diagnostics, m)?)?;
    m.add_function(wrap_pyfunction!(health, m)?)?;
    m.add_function(wrap_pyfunction!(is_config_loaded, m)?)?;
    m.add_function(wrap_pyfunction!(initialize_tracing, m)?)?;
    m.add_function(wrap_pyfunction!(remove_offerings, m)?)?;
    m.add_function(wrap_pyfunction!(restart, m)?)?;
    m.add_function(wrap_pyfunction!(notify, m)?)?;
    m.add_function(wrap_pyfunction!(run, m)?)?;
    m.add_function(wrap_pyfunction!(send_result, m)?)?;
    m.add_function(wrap_pyfunction!(status, m)?)?;
    m.add_function(wrap_pyfunction!(sync_offerings, m)?)?;

    errors::register(m)?;

    m.add_class::<Health>()?;
    m.add_class::<RestartResponse>()?;
    m.add_class::<Diagnostics>()?;
    m.add_class::<DiagnosticsReport>()?;
    m.add_class::<NotificationStatistics>()?;
    m.add_class::<FailedJobEntry>()?;
    m.add_class::<SlowJobEntry>()?;
    m.add_class::<ExpiredJobEntry>()?;
    m.add_class::<RunningJobEntry>()?;
    m.add_class::<Job>()?;
    m.add_class::<Notification>()?;
    m.add_class::<UserIdentifier>()?;
    m.add_class::<ProjectIdentifier>()?;
    m.add_class::<PortalIdentifier>()?;
    m.add_class::<UserMapping>()?;
    m.add_class::<ProjectMapping>()?;
    m.add_class::<Uuid>()?;
    m.add_class::<Destination>()?;
    m.add_class::<Instruction>()?;
    m.add_class::<Status>()?;
    m.add_class::<DateRange>()?;
    m.add_class::<Node>()?;
    m.add_class::<Allocation>()?;
    m.add_class::<Usage>()?;
    m.add_class::<UsageUnit>()?;
    m.add_class::<Amount>()?;
    m.add_class::<UsageReport>()?;
    m.add_class::<ProjectUsageReport>()?;
    m.add_class::<DailyProjectUsageReport>()?;
    m.add_class::<ProjectStorageReport>()?;
    m.add_class::<StorageReport>()?;
    m.add_class::<DomainPattern>()?;
    m.add_class::<SpendProfileEntry>()?;
    m.add_class::<Link>()?;
    m.add_class::<Note>()?;
    m.add_class::<MembershipControl>()?;
    m.add_class::<AwardDetails>()?;
    m.add("ProjectDetails", m.py().get_type::<AwardDetails>())?;
    m.add_class::<ProjectTemplate>()?;
    m.add_class::<StorageSize>()?;
    m.add_class::<StorageUsage>()?;
    m.add_class::<QuotaLimit>()?;
    m.add_class::<Quota>()?;
    m.add_class::<Volume>()?;

    Ok(())
}

#[cfg(feature = "generate-stubs")]
define_stub_info_gatherer!(stub_info_gatherer);
