//! Shared search requests, results and cancellation for the editor and GTK shell.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rustpad_contracts::Version;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchQuery {
    pub text: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub regex: bool,
    pub multiline: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SearchScope {
    Selection,
    #[default]
    Document,
    OpenTabs,
    Folder(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchTarget {
    Document(Version),
    File(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub target: SearchTarget,
    pub range: Range<usize>,
    pub line: usize,
    pub column: usize,
    pub preview: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedMatch {
    pub range: Range<usize>,
    pub groups: Vec<Option<Range<usize>>>,
    pub names: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub fn check(&self) -> Result<(), SearchError> {
        if self.is_cancelled() {
            Err(SearchError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchError {
    InvalidQuery(String),
    InvalidReplacement(String),
    InvalidScope,
    Cancelled,
    MatchLimit,
}

impl fmt::Display for SearchError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidQuery(message) | Self::InvalidReplacement(message) => {
                out.write_str(message)
            }
            Self::InvalidScope => out.write_str("Invalid search scope"),
            Self::Cancelled => out.write_str("Search cancelled"),
            Self::MatchLimit => out.write_str("Regular expression exceeded its work limit"),
        }
    }
}

impl std::error::Error for SearchError {}
pub mod in_files;
pub mod literal;
pub mod open_tabs;
pub mod regex;
pub mod replace_document;
pub mod replace_files;
pub mod walk;
pub mod large;
