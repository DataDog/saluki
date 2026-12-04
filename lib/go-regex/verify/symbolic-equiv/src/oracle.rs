use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub type Spans = Vec<Vec<i32>>;

#[derive(Deserialize)]
pub struct NativeMatch {
    pub is_match: bool,
    pub captures: Option<Spans>,
}

#[derive(Deserialize)]
pub struct LeanMatch {
    pub matches: Spans,
}

#[derive(Deserialize)]
struct LeanMatches {
    results: Vec<LeanMatch>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LeanResponse<T> {
    Error { err: String },
    Success(T),
}

#[derive(Deserialize)]
pub struct UnicodeInfo {
    pub go: String,
    pub unicode: String,
}

#[derive(Serialize)]
struct Request<'a> {
    op: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pattern: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    inputs: &'a [String],
}

pub struct Oracle {
    name: &'static str,
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
    reply: String,
}

impl Oracle {
    pub fn go() -> io::Result<Self> {
        Self::start(
            "Go",
            Command::new(concat!(env!("OUT_DIR"), "/go-prog-dump")).arg("--serve"),
        )
    }

    pub fn lean() -> io::Result<Self> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../lean/.lake/build/bin/go_regex_oracle"
        );
        Self::start("Lean", &mut Command::new(path)).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("start Lean oracle {path}: {e}; run lake build in lib/go-regex/lean"),
            )
        })
    }

    fn start(name: &'static str, command: &mut Command) -> io::Result<Self> {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()?;
        Ok(Self {
            name,
            input: BufWriter::new(child.stdin.take().unwrap()),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            reply: String::new(),
        })
    }

    pub fn request<T: DeserializeOwned>(
        &mut self, op: &str, pattern: Option<&str>, inputs: &[String],
    ) -> io::Result<T> {
        serde_json::to_writer(&mut self.input, &Request { op, pattern, inputs })?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        self.reply.clear();
        if self.output.read_line(&mut self.reply)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{} oracle exited during {op} {pattern:?}", self.name),
            ));
        }
        serde_json::from_str(&self.reply).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} oracle response to {op} {pattern:?}: {e}", self.name),
            )
        })
    }

    pub fn lean_request<T: DeserializeOwned>(&mut self, op: &str, pattern: &str, inputs: &[String]) -> io::Result<T> {
        match self.request(op, Some(pattern), inputs)? {
            LeanResponse::Error { err } => Err(io::Error::other(format!("Lean oracle {op} {pattern:?}: {err}"))),
            LeanResponse::Success(response) => Ok(response),
        }
    }

    pub fn lean_matches(&mut self, pattern: &str, inputs: &[String]) -> io::Result<Vec<LeanMatch>> {
        let response: LeanMatches = self.lean_request("eval", pattern, inputs)?;
        Ok(response.results)
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
