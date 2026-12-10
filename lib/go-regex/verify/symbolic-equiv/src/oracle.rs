use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

pub type Spans = Vec<Vec<i32>>;

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
pub struct Eval {
    pub ok: bool,
    #[serde(default)]
    pub num_subexp: usize,
    #[serde(default)]
    pub subexp_names: Vec<String>,
    #[serde(default)]
    pub results: Vec<EvalMatch>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct EvalMatch {
    pub is_match: Option<bool>,
    pub find_all: Option<Vec<[i32; 2]>>,
    pub matches: Spans,
    pub replaced: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ProgramResponse<T> {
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
    #[serde(skip_serializing_if = "str::is_empty")]
    repl: &'a str,
}

pub struct Oracle {
    name: &'static str,
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
    reply: String,
}

impl Oracle {
    pub fn go_dump() -> io::Result<Self> {
        Self::start(
            "Go prog dump",
            Command::new(concat!(env!("OUT_DIR"), "/go-prog-dump")).arg("--serve"),
        )
    }

    pub fn go_live() -> io::Result<Self> {
        Self::start("Go live", &mut Command::new(concat!(env!("OUT_DIR"), "/go-oracle")))
    }

    pub fn lean() -> io::Result<Self> {
        let path = std::env::var_os("GO_REGEX_LEAN_ORACLE").unwrap_or_else(|| concat!(
            env!("CARGO_MANIFEST_DIR"), "/../../lean/.lake/build/bin/go_regex_oracle"
        ).into());
        Self::start("Lean", &mut Command::new(&path)).map_err(|e| {
            io::Error::new(e.kind(), format!("start Lean oracle {path:?}: {e}; run lake build in lib/go-regex/lean"))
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

    pub fn query<T: DeserializeOwned>(&mut self, op: &str) -> io::Result<T> {
        self.request(op, None, &[], "")
    }

    fn request<T: DeserializeOwned>(
        &mut self, op: &str, pattern: Option<&str>, inputs: &[String], repl: &str,
    ) -> io::Result<T> {
        serde_json::to_writer(&mut self.input, &Request { op, pattern, inputs, repl })?;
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

    pub fn program<T: DeserializeOwned>(&mut self, pattern: &str) -> io::Result<Result<T, String>> {
        Ok(match self.request("prog", Some(pattern), &[], "")? {
            ProgramResponse::Error { err } => Err(err),
            ProgramResponse::Success(response) => Ok(response),
        })
    }

    pub fn eval(&mut self, pattern: &str, inputs: &[String], repl: &str) -> io::Result<Eval> {
        let mut eval: Eval = self.request("eval", Some(pattern), inputs, repl)?;
        if eval.ok {
            if eval.results.len() != inputs.len() {
                return Err(io::Error::other(format!("{} returned {} rows for {} inputs", self.name, eval.results.len(), inputs.len())));
            }
            for result in &mut eval.results {
                if self.name == "Lean" {
                    // OracleMain exposes capture rows, from which these Go operations are defined.
                    result.is_match = Some(!result.matches.is_empty());
                    result.find_all = Some(result.matches.iter().map(|row| [row[0], row[1]]).collect());
                } else if result.is_match.is_none() || result.find_all.is_none() {
                    return Err(io::Error::other("Go oracle omitted is_match or find_all"));
                }
            }
        }
        Ok(eval)
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
