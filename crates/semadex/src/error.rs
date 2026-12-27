//! One error type, and the exit codes that are part of the public contract.

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The query was valid and nothing matched.
    NotFound,
    /// Several symbols match; `candidates` lists them, the first of many.
    Ambiguous,
    /// The command line or the request is wrong.
    Usage,
    /// No installed plugin handles this file or project.
    NoEngine,
    /// A file could not be read or written.
    Io,
    /// No answer in the time that `--within` gives.
    Late,
    /// An engine failed, or semadex itself did.
    Internal,
}

impl Kind {
    pub fn exit_code(self) -> i32 {
        match self {
            Kind::NotFound => 1,
            Kind::Ambiguous => 2,
            Kind::Usage => 3,
            Kind::NoEngine => 4,
            Kind::Io => 5,
            Kind::Internal => 6,
            Kind::Late => 7,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::NotFound => "not-found",
            Kind::Ambiguous => "ambiguous",
            Kind::Usage => "usage",
            Kind::NoEngine => "no-engine",
            Kind::Io => "io",
            Kind::Internal => "internal",
            Kind::Late => "late",
        }
    }

    fn parse(name: &str) -> Kind {
        [Kind::NotFound, Kind::Ambiguous, Kind::Usage, Kind::NoEngine, Kind::Io, Kind::Late]
            .into_iter()
            .find(|k| k.name() == name)
            .unwrap_or(Kind::Internal)
    }
}

#[derive(Debug, Clone)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    /// Copy-pasteable references, for `Ambiguous`.
    pub candidates: Vec<String>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Error { kind, message: message.into(), candidates: Vec::new() }
    }
    pub fn not_found(m: impl Into<String>) -> Self {
        Self::new(Kind::NotFound, m)
    }
    pub fn usage(m: impl Into<String>) -> Self {
        Self::new(Kind::Usage, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(Kind::Internal, m)
    }
    pub fn io(what: impl std::fmt::Display, e: impl std::fmt::Display) -> Self {
        Self::new(Kind::Io, format!("{what}: {e}"))
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({"kind": self.kind.name(), "message": self.message});
        if !self.candidates.is_empty() {
            v["candidates"] = json!(self.candidates);
        }
        v
    }

    pub fn from_json(v: &Value) -> Self {
        Error {
            kind: Kind::parse(v["kind"].as_str().unwrap_or("")),
            message: v["message"].as_str().unwrap_or("unknown error").to_owned(),
            candidates: v["candidates"]
                .as_array()
                .map(|a| a.iter().filter_map(|c| c.as_str().map(str::to_owned)).collect())
                .unwrap_or_default(),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
