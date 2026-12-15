//! Deterministic test doubles for interface tests in leaf crates.
//!
//! These never replace the real JSON/XML formatters or the GTK editor in the
//! application. They exist so crates can test their wiring against the shared
//! contracts without depending on each other.

use std::cell::RefCell;

use crate::{Command, Diagnostic, Formatter};

/// Upper-cases on pretty print, strips ASCII whitespace on minify and rejects
/// any input containing `reject` with a diagnostic at that character.
/// Every request is recorded in order.
#[derive(Debug)]
pub struct ScriptedFormatter {
    pub reject: char,
    calls: RefCell<Vec<(Command, String)>>,
}

impl Default for ScriptedFormatter {
    fn default() -> Self {
        Self::rejecting('!')
    }
}

impl ScriptedFormatter {
    pub fn rejecting(reject: char) -> Self {
        Self {
            reject,
            calls: RefCell::new(Vec::new()),
        }
    }

    /// Requests received so far, with the exact input text.
    pub fn calls(&self) -> Vec<(Command, String)> {
        self.calls.borrow().clone()
    }

    fn check(&self, command: Command, input: &str) -> Result<(), Diagnostic> {
        self.calls.borrow_mut().push((command, input.to_owned()));
        match input.find(self.reject) {
            Some(byte) => Err(Diagnostic::at(input, byte, "scripted rejection")
                .expect("find returns a char boundary")),
            None => Ok(()),
        }
    }
}

impl Formatter for ScriptedFormatter {
    fn pretty_print(&self, input: &str) -> Result<String, Diagnostic> {
        self.check(Command::PrettyPrint, input)?;
        Ok(input.to_uppercase())
    }

    fn minify(&self, input: &str) -> Result<String, Diagnostic> {
        self.check(Command::Minify, input)?;
        Ok(input.chars().filter(|c| !c.is_ascii_whitespace()).collect())
    }

    fn validate(&self, input: &str) -> Result<(), Diagnostic> {
        self.check(Command::Validate, input)
    }
}
