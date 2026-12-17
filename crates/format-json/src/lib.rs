pub mod minify;
pub mod tree;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

pub fn validate(input: &str) -> Result<(), Diagnostic> {
    Parser::new(input, None).parse()
}

pub fn pretty_print(input: &str) -> Result<String, Diagnostic> {
    let mut output = String::with_capacity(input.len());
    Parser::new(input, Some(&mut output)).parse()?;
    Ok(output)
}

struct Parser<'a> {
    input: &'a str,
    pos: usize,
    output: Option<&'a mut String>,
    newline: &'static str,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str, output: Option<&'a mut String>) -> Self {
        let newline = match input.find(['\r', '\n']).map(|i| &input[i..]) {
            Some(s) if s.starts_with("\r\n") => "\r\n",
            Some(s) if s.starts_with('\r') => "\r",
            _ => "\n",
        };
        Self {
            input,
            pos: 0,
            output,
            newline,
        }
    }

    fn error(&self, message: &str) -> Diagnostic {
        let mut line = 1;
        let mut column = 1;
        let mut chars = self.input[..self.pos].chars().peekable();
        while let Some(c) = chars.next() {
            if matches!(c, '\r' | '\n') {
                if c == '\r' {
                    chars.next_if_eq(&'\n');
                }
                line += 1;
                column = 1;
            } else {
                column += 1;
            }
        }
        Diagnostic {
            line,
            column,
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.pos).copied()
    }

    fn take(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn whitespace(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn emit(&mut self, text: &str) {
        if let Some(out) = &mut self.output {
            out.push_str(text);
        }
    }

    fn indent(&mut self, depth: usize) {
        if let Some(out) = &mut self.output {
            out.push_str(self.newline);
            for _ in 0..depth {
                out.push_str("  ");
            }
        }
    }

    fn parse(&mut self) -> Result<(), Diagnostic> {
        if self.input.starts_with('\u{feff}') {
            self.pos = '\u{feff}'.len_utf8();
            self.emit("\u{feff}");
        }
        // Each nonempty container leaves its closing delimiter on the stack.
        let mut stack = Vec::new();
        self.whitespace();
        'value: loop {
            let start = self.pos;
            match self.peek() {
                Some(open @ (b'{' | b'[')) => {
                    let close = if open == b'{' { b'}' } else { b']' };
                    self.pos += 1;
                    self.emit(&self.input[start..self.pos]);
                    self.whitespace();
                    if !self.take(close) {
                        stack.push(close);
                        self.item(close, stack.len())?;
                        continue;
                    }
                    self.emit(&self.input[self.pos - 1..self.pos]);
                }
                _ => {
                    self.scalar()?;
                    self.emit(&self.input[start..self.pos]);
                }
            }

            // A completed value can finish several enclosing containers.
            self.whitespace();
            while let Some(&close) = stack.last() {
                if self.take(b',') {
                    self.emit(",");
                    self.whitespace();
                    self.item(close, stack.len())?;
                    continue 'value;
                }
                if !self.take(close) {
                    return Err(self.error(if close == b'}' {
                        "Expected ',' or '}'"
                    } else {
                        "Expected ',' or ']'"
                    }));
                }
                stack.pop();
                self.indent(stack.len());
                self.emit(&self.input[self.pos - 1..self.pos]);
                self.whitespace();
            }
            return if self.peek().is_none() {
                Ok(())
            } else {
                Err(self.error("Unexpected text after JSON value"))
            };
        }
    }

    fn item(&mut self, close: u8, depth: usize) -> Result<(), Diagnostic> {
        self.indent(depth);
        if close == b'}' {
            let start = self.pos;
            self.string()?;
            self.emit(&self.input[start..self.pos]);
            self.whitespace();
            if !self.take(b':') {
                return Err(self.error("Expected ':' after object key"));
            }
            self.emit(": ");
            self.whitespace();
        }
        Ok(())
    }

    fn scalar(&mut self) -> Result<(), Diagnostic> {
        let literal = match self.peek() {
            Some(b'"') => return self.string(),
            Some(b'-' | b'0'..=b'9') => return self.number(),
            Some(b't') => "true",
            Some(b'f') => "false",
            Some(b'n') => "null",
            _ => return Err(self.error("Expected a JSON value")),
        };
        for byte in literal.bytes() {
            if !self.take(byte) {
                return Err(self.error(&format!("Expected '{literal}'")));
            }
        }
        Ok(())
    }

    fn digits(&mut self) -> Result<(), Diagnostic> {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(self.error("Expected a digit"));
        }
        Ok(())
    }

    fn number(&mut self) -> Result<(), Diagnostic> {
        self.take(b'-');
        if !self.take(b'0') {
            self.digits()?;
        }
        if self.take(b'.') {
            self.digits()?;
        }
        if self.take(b'e') || self.take(b'E') {
            if !self.take(b'+') {
                self.take(b'-');
            }
            self.digits()?;
        }
        Ok(())
    }

    fn string(&mut self) -> Result<(), Diagnostic> {
        if !self.take(b'"') {
            return Err(self.error("Expected a quoted object key"));
        }
        loop {
            match self.peek() {
                None => return Err(self.error("Unterminated string")),
                Some(b'"') => {
                    self.pos += 1;
                    return Ok(());
                }
                Some(0..=31) => return Err(self.error("Unescaped control character")),
                Some(b'\\') => {
                    self.pos += 1;
                    match self.peek() {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                            self.pos += 1
                        }
                        Some(b'u') => {
                            self.pos += 1;
                            for _ in 0..4 {
                                if !self.peek().is_some_and(|b| b.is_ascii_hexdigit()) {
                                    return Err(self.error("Expected a hexadecimal digit"));
                                }
                                self.pos += 1;
                            }
                        }
                        _ => return Err(self.error("Invalid string escape")),
                    }
                }
                // All delimiters and control characters are ASCII.
                Some(_) => self.pos += 1,
            }
        }
    }
}

#[cfg(test)]
mod tests;
