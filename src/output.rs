use serde::Serialize;
use std::fmt;
use std::process;

/// Failure classifications per CLAUDE.md / validation strategy.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum FailureClass {
    #[serde(rename = "FAIL_BUG")]
    Bug,
    #[serde(rename = "FAIL_UNSUPPORTED")]
    Unsupported,
    #[serde(rename = "FAIL_UNIMPLEMENTED")]
    Unimplemented,
    #[serde(rename = "FAIL_FALSE_CLAIM")]
    FalseClaim,
    #[serde(rename = "FAIL_UNSUPPORTED_IN_LOCAL_MODE")]
    UnsupportedInLocalMode,
    #[serde(rename = "FAIL_PLAN_REQUIRED")]
    PlanRequired,
    #[serde(rename = "FAIL_CONFIRMATION_REQUIRED")]
    ConfirmationRequired,
    #[serde(rename = "FAIL_QUOTA_EXCEEDED")]
    QuotaExceeded,
    #[serde(rename = "FAIL_LICENSE_INVALID")]
    LicenseInvalid,
    /// Server-side or transport failure surfaced through the API (failed
    /// jobs, network errors while polling). Not a CLI defect — operators
    /// should look at the server/job, not this binary. (ENS-651 review.)
    #[serde(rename = "FAIL_API_ERROR")]
    ApiError,
    /// Client-side deadline elapsed while waiting on the server (e.g. job
    /// polling hit --timeout-secs). The operation may still be running
    /// server-side. (ENS-651 review.)
    #[serde(rename = "FAIL_TIMEOUT")]
    Timeout,
    /// The CLI could not reach the endpoint it was configured to talk to —
    /// nothing listening, or the deadline elapsed before a response. The
    /// endpoint, the profile, or whether the stack is running is what needs
    /// fixing; the binary itself is fine.
    ///
    /// Distinct from `Bug` on purpose: an unreachable endpoint is the most
    /// common first-contact failure there is, and classifying it `FAIL_BUG`
    /// told every new user their stack being down was an Enscrive defect.
    #[serde(rename = "FAIL_CONFIG")]
    Config,
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bug => write!(f, "FAIL_BUG"),
            Self::Unsupported => write!(f, "FAIL_UNSUPPORTED"),
            Self::Unimplemented => write!(f, "FAIL_UNIMPLEMENTED"),
            Self::FalseClaim => write!(f, "FAIL_FALSE_CLAIM"),
            Self::UnsupportedInLocalMode => write!(f, "FAIL_UNSUPPORTED_IN_LOCAL_MODE"),
            Self::PlanRequired => write!(f, "FAIL_PLAN_REQUIRED"),
            Self::ConfirmationRequired => write!(f, "FAIL_CONFIRMATION_REQUIRED"),
            Self::QuotaExceeded => write!(f, "FAIL_QUOTA_EXCEEDED"),
            Self::LicenseInvalid => write!(f, "FAIL_LICENSE_INVALID"),
            Self::ApiError => write!(f, "FAIL_API_ERROR"),
            Self::Timeout => write!(f, "FAIL_TIMEOUT"),
            Self::Config => write!(f, "FAIL_CONFIG"),
        }
    }
}

/// Exit codes.
pub const EXIT_SUCCESS: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_UNSUPPORTED: i32 = 2;
pub const EXIT_CONFIG: i32 = 3;
#[allow(dead_code)]
pub const EXIT_PLAN_REQUIRED: i32 = 4;
#[allow(dead_code)]
pub const EXIT_CONFIRMATION_REQUIRED: i32 = 5;
#[allow(dead_code)]
pub const EXIT_QUOTA_EXCEEDED: i32 = 6;
#[allow(dead_code)]
pub const EXIT_LICENSE_INVALID: i32 = 7;

/// Output format selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Human,
    Json,
}

/// Structured CLI response envelope.
#[derive(Debug, Serialize)]
pub struct CliResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<FailureClass>,
    pub exit_code: i32,
}

impl CliResponse {
    pub fn success(command: &str, data: serde_json::Value) -> Self {
        Self {
            ok: true,
            command: Some(command.to_string()),
            data: Some(data),
            error: None,
            failure_class: None,
            exit_code: EXIT_SUCCESS,
        }
    }

    pub fn fail(command: &str, error: String, class: FailureClass, exit_code: i32) -> Self {
        Self {
            ok: false,
            command: Some(command.to_string()),
            data: None,
            error: Some(error),
            failure_class: Some(class),
            exit_code,
        }
    }

    /// Only exercised by tests today (call sites build `FailureClass::Unsupported`
    /// via `CliResponse::fail` directly); kept as the documented shorthand
    /// constructor for future call sites.
    #[allow(dead_code)]
    pub fn unsupported(command: &str, message: &str) -> Self {
        Self::fail(
            command,
            message.to_string(),
            FailureClass::Unsupported,
            EXIT_UNSUPPORTED,
        )
    }

    /// A search says when a filter left fewer results than were asked for and
    /// not everything was looked at (DEV-72).
    fn note(&self) -> Option<&'static str> {
        let data = self.data.as_ref().filter(|_| self.ok)?;
        (data.get("may_be_incomplete")?.as_bool()?)
            .then_some("There may be more matches than shown. A narrower filter or a higher --limit can bring more.")
    }

    /// Print and exit with the appropriate code.
    pub fn emit(self, format: OutputFormat) -> ! {
        let code = self.exit_code;
        // On stderr in both formats: stdout stays one JSON document.
        if let Some(note) = self.note() {
            eprintln!("{note}");
        }
        match format {
            OutputFormat::Json => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&self).expect("serialize response")
                );
            }
            OutputFormat::Human => {
                if self.ok {
                    if let Some(data) = &self.data {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(data).expect("serialize data")
                        );
                    }
                } else {
                    eprintln!(
                        "[{}] {}",
                        self.failure_class
                            .as_ref()
                            .map_or("ERROR".to_string(), |c| c.to_string()),
                        self.error.as_deref().unwrap_or("unknown error")
                    );
                }
            }
        }
        process::exit(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_response_shape() {
        let r = CliResponse::success("search", serde_json::json!({"results": []}));
        assert!(r.ok);
        assert_eq!(r.exit_code, EXIT_SUCCESS);
        assert!(r.failure_class.is_none());
        assert_eq!(r.command.as_deref(), Some("search"));
    }

    #[test]
    fn unsupported_response_shape() {
        let r = CliResponse::unsupported(
            "evals run-beir",
            "evals namespace is not yet available on public /v1",
        );
        assert!(!r.ok);
        assert_eq!(r.exit_code, EXIT_UNSUPPORTED);
        assert_eq!(r.failure_class, Some(FailureClass::Unsupported));
    }

    #[test]
    fn failure_class_display() {
        assert_eq!(FailureClass::Bug.to_string(), "FAIL_BUG");
        assert_eq!(FailureClass::Unsupported.to_string(), "FAIL_UNSUPPORTED");
        assert_eq!(
            FailureClass::Unimplemented.to_string(),
            "FAIL_UNIMPLEMENTED"
        );
        assert_eq!(FailureClass::FalseClaim.to_string(), "FAIL_FALSE_CLAIM");
        assert_eq!(
            FailureClass::UnsupportedInLocalMode.to_string(),
            "FAIL_UNSUPPORTED_IN_LOCAL_MODE"
        );
        assert_eq!(FailureClass::PlanRequired.to_string(), "FAIL_PLAN_REQUIRED");
        assert_eq!(
            FailureClass::ConfirmationRequired.to_string(),
            "FAIL_CONFIRMATION_REQUIRED"
        );
        assert_eq!(
            FailureClass::QuotaExceeded.to_string(),
            "FAIL_QUOTA_EXCEEDED"
        );
        assert_eq!(
            FailureClass::LicenseInvalid.to_string(),
            "FAIL_LICENSE_INVALID"
        );
        assert_eq!(FailureClass::ApiError.to_string(), "FAIL_API_ERROR");
        assert_eq!(FailureClass::Timeout.to_string(), "FAIL_TIMEOUT");
        assert_eq!(FailureClass::Config.to_string(), "FAIL_CONFIG");
    }

    #[test]
    fn new_failure_classes_serde() {
        for (class, expected) in [
            (
                FailureClass::UnsupportedInLocalMode,
                "FAIL_UNSUPPORTED_IN_LOCAL_MODE",
            ),
            (FailureClass::PlanRequired, "FAIL_PLAN_REQUIRED"),
            (
                FailureClass::ConfirmationRequired,
                "FAIL_CONFIRMATION_REQUIRED",
            ),
            (FailureClass::QuotaExceeded, "FAIL_QUOTA_EXCEEDED"),
            (FailureClass::LicenseInvalid, "FAIL_LICENSE_INVALID"),
            (FailureClass::ApiError, "FAIL_API_ERROR"),
            (FailureClass::Timeout, "FAIL_TIMEOUT"),
            (FailureClass::Config, "FAIL_CONFIG"),
        ] {
            let r = CliResponse::fail("cmd", "msg".to_string(), class, 1);
            let json = serde_json::to_value(&r).unwrap();
            assert_eq!(json["failure_class"], expected, "class {class:?}");
        }
    }

    #[test]
    fn new_exit_codes_distinct() {
        // Ensure the new exit codes don't collide with existing ones.
        let codes = [
            EXIT_SUCCESS,
            EXIT_FAILURE,
            EXIT_UNSUPPORTED,
            EXIT_CONFIG,
            EXIT_PLAN_REQUIRED,
            EXIT_CONFIRMATION_REQUIRED,
            EXIT_QUOTA_EXCEEDED,
            EXIT_LICENSE_INVALID,
        ];
        let mut sorted = codes.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), codes.len(), "exit codes must be distinct");
    }

    #[test]
    fn failure_class_serde() {
        let r = CliResponse::unsupported("test", "msg");
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["failure_class"], "FAIL_UNSUPPORTED");
    }

    #[test]
    fn success_json_omits_error_fields() {
        let r = CliResponse::success("search", serde_json::json!({}));
        let json = serde_json::to_value(&r).unwrap();
        assert!(json.get("error").is_none());
        assert!(json.get("failure_class").is_none());
    }

    #[test]
    fn fail_json_omits_data() {
        let r = CliResponse::unsupported("cmd", "reason");
        let json = serde_json::to_value(&r).unwrap();
        assert!(json.get("data").is_none());
    }
}
