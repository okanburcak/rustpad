// RustPad highlighting example — Rust source file
// This fixture demonstrates syntax highlighting for Rust.

/// Documentation comment for a struct
#[derive(Debug, Clone, PartialEq)]
pub struct Position {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl Position {
    /// Create a new diagnostic position.
    pub fn new(line: usize, column: usize, message: &str) -> Self {
        Self {
            line,
            column,
            message: message.to_string(),
        }
    }

    /// Check if this position is valid (1-based).
    pub fn is_valid(&self) -> bool {
        self.line > 0 && self.column > 0
    }
}

/// Format JSON with proper indentation.
pub fn pretty_print(input: &str) -> Result<String, Position> {
    let value: serde_json::Value = serde_json::from_str(input)
        .map_err(|e| {
            let line = e.line();
            let column = e.column();
            Position::new(line, column, e.to_string())
        })?;
    serde_json::to_string_pretty(&value)
        .map_err(|e| Position::new(0, 0, e.to_string()))
}

/// Validate JSON input.
pub fn validate(input: &str) -> Result<(), Position> {
    serde_json::from_str::<serde_json::Value>(input)
        .map(|_| ())
        .map_err(|e| {
            let line = e.line();
            let column = e.column();
            Position::new(line, column, e.to_string())
        })
}

// Generic function with trait bounds
fn process<T: AsRef<str>>(items: &[T]) -> Vec<String> {
    items
        .iter()
        .map(|item| item.as_ref().to_uppercase())
        .collect()
}

// Lifetimes and references
fn longest<'a>(x: &'a str, y: &'a str) -> &'a str {
    if x.len() > y.len() { x } else { y }
}

// Enum with variants
#[repr(u8)]
enum Status {
    Active = 0,
    Inactive = 1,
    Error(String),
    Unknown,
}

// Async function
async fn read_file(path: &str) -> Result<String, std::io::Error> {
    std::fs::read_to_string(path)
}

// Constant and static declarations
const MAX_SIZE: usize = 1024 * 1024;
static APP_NAME: &str = "RustPad";

// Macro invocation
macro_rules! measure {
    ($expr:expr) => {
        {
            let start = std::time::Instant::now();
            let result = $expr;
            let elapsed = start.elapsed();
            println!("Elapsed: {:?}", elapsed);
            result
        }
    };
}

fn main() {
    let items = vec!["hello", "world", "from", "RustPad"];
    let processed = process(&items);
    for item in processed {
        match item {
            ref s if s.starts_with("H") => println!("Found: {}", s),
            _ => println!("Other: {}", item),
        }
    }

    // Closure with type annotations
    let add = |a: i32, b: i32| -> i32 { a + b };
    let sum = add(40, 2);
    assert_eq!(sum, 42);

    // Pattern matching
    let status = Status::Active;
    match status {
        Status::Active => println!("Active"),
        Status::Inactive => println!("Inactive"),
        Status::Error(msg) => eprintln!("Error: {}", msg),
        Status::Unknown => println!("Unknown"),
    }
}