//! One error type: `Invalid` carries a message that is safe to show to the user.

use std::fmt;

use serde_json::Value;

#[derive(Debug)]
pub enum Error {
    Invalid(String),
    /// A record that does not exist or was deleted (Python `KeyError`; HTTP 404).
    Missing,
    /// Request fields that fail their contract (Python `ValidationError`; HTTP 422).
    Unprocessable(Vec<Value>),
    Db(rusqlite::Error),
    Io(std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn invalid<T>(message: &str) -> Result<T> {
    Err(Error::Invalid(message.to_string()))
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::Invalid(message) => f.write_str(message),
            Error::Missing => f.write_str("The task or record was deleted."),
            Error::Unprocessable(details) => {
                let first = details.first().and_then(|item| item["msg"].as_str());
                f.write_str(first.unwrap_or("Please check your input."))
            }
            Error::Db(error) => write!(f, "{error}"),
            Error::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Error::Db(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Error::Io(error)
    }
}
