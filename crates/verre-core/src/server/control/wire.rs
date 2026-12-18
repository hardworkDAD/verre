use std::io;

use serde::{Deserialize, Serialize};

use crate::sessions::handoff::{Answer, Observation};

use super::VERSION;

pub(super) const MAX_REQUEST_BYTES: u64 = 8192;

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "op",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(super) enum Operation {
    Inspect {
        thread_id: String,
        after: Option<String>,
    },
    Read {
        thread_id: String,
        end_id: String,
    },
}

impl Operation {
    pub(super) fn validate(&self) -> io::Result<()> {
        fn valid(s: &str) -> bool {
            !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
        }
        let ok = match self {
            Self::Inspect { thread_id, after } => {
                valid(thread_id) && after.as_deref().is_none_or(valid)
            }
            Self::Read { thread_id, end_id } => valid(thread_id) && valid(end_id),
        };
        if ok {
            Ok(())
        } else {
            Err(invalid("Invalid control identifier"))
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct Request {
    pub api_version: u8,
    pub operation: Operation,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Response {
    pub api_version: u8,
    pub result: Reply,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub(super) enum Reply {
    Observation(Observation),
    Answer(Answer),
    Fault(Fault),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Fault {
    UnsupportedVersion,
    InvalidRequest,
    ThreadNotResident,
    UnknownCompletion,
    ResultsDisabled,
}

impl Fault {
    pub(super) fn error(self) -> io::Error {
        use io::ErrorKind::*;
        let (kind, detail) = match self {
            Self::UnsupportedVersion => (Unsupported, "Unsupported local control version"),
            Self::InvalidRequest => (InvalidInput, "Invalid local control request"),
            Self::ThreadNotResident => (NotFound, "Thread is not resident in this service"),
            Self::UnknownCompletion => (
                NotFound,
                "Completion ID is absent or not confirmed for this thread",
            ),
            Self::ResultsDisabled => (
                PermissionDenied,
                "Result text is disabled; the service owner must enable --control-results",
            ),
        };
        io::Error::new(kind, detail)
    }
}

pub(super) fn invalid(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}

pub(super) fn respond(core: &crate::Core, request: Request, allow_results: bool) -> Reply {
    if request.api_version != VERSION {
        return Reply::Fault(Fault::UnsupportedVersion);
    }
    if request.operation.validate().is_err() {
        return Reply::Fault(Fault::InvalidRequest);
    }
    match request.operation {
        Operation::Inspect { thread_id, after } => match core.sessions.get(&thread_id) {
            None => Reply::Fault(Fault::ThreadNotResident),
            Some(thread) => thread
                .observe(after.as_deref())
                .map(Reply::Observation)
                .unwrap_or(Reply::Fault(Fault::UnknownCompletion)),
        },
        Operation::Read { .. } if !allow_results => Reply::Fault(Fault::ResultsDisabled),
        Operation::Read { thread_id, end_id } => match core.sessions.get(&thread_id) {
            None => Reply::Fault(Fault::ThreadNotResident),
            Some(thread) => thread
                .answer(&end_id)
                .map(Reply::Answer)
                .unwrap_or(Reply::Fault(Fault::UnknownCompletion)),
        },
    }
}
