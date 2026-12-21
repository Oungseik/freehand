//! A content-addressed request trace kept outside the model's editable session.
//! Transport diagnostics contain only timings and fixed labels, never headers or server error text.
use crate::{Home, directory, meter::grouped, now, write};
use anyhow::{Context, Result, bail, ensure};
use freehand_openai::{TransportStats, Usage};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
};

const HOLE: &str = "<items>";

fn trace_dir(home: &Home, id: &str, create: bool) -> Result<PathBuf> {
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "Invalid session ID"
    );
    let base = home.0.join("trace");
    let dir = base.join(id);
    for path in [&base, &dir] {
        if create {
            directory(path)?;
        } else {
            ensure!(
                path.symlink_metadata().is_ok_and(|m| m.is_dir()),
                "{id} has no call trace: sessions record one from this version of Freehand on."
            );
        }
    }
    Ok(dir)
}

fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn rows<T: DeserializeOwned>(path: &Path, mut handle: impl FnMut(T) -> Result<()>) -> Result<()> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        meta => {
            let meta = meta?;
            ensure!(
                meta.is_file() && meta.nlink() == 1,
                "Unsafe trace file {}",
                path.display()
            );
        }
    }
    let file = BufReader::new(File::open(path)?);
    for (index, line) in file.split(b'\n').enumerate() {
        let line = line?;
        match serde_json::from_slice(&line) {
            Ok(item) => handle(item)?,
            // A process can die partway through an append. A resumed writer
            // starts on a new line, so the cut record remains isolated.
            Err(e) if e.is_eof() => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("{} line {}", path.display(), index + 1));
            }
        }
    }
    Ok(())
}

pub(crate) fn last_turn(home: &Home, id: &str) -> Result<u64> {
    if !home.0.join("trace").join(id).try_exists()? {
        return Ok(0);
    }
    let mut turn = 0;
    rows(
        &trace_dir(home, id, false)?.join("requests.jsonl"),
        |row: Value| {
            if let Some(n) = row["turn"].as_u64() {
                turn = turn.max(n);
            }
            Ok(())
        },
    )?;
    Ok(turn)
}

fn appender(path: &Path) -> Result<File> {
    let mut file = File::options()
        .append(true)
        .read(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    let len = file.metadata()?.len();
    if len > 0 {
        let mut last = [0];
        file.read_exact_at(&mut last, len - 1)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    Ok(file)
}

fn append(file: &mut File, value: &impl Serialize) -> Result<()> {
    let mut raw = serde_json::to_vec(value)?;
    raw.push(b'\n');
    file.write_all(&raw)?;
    Ok(())
}

pub struct Trace {
    blobs: File,
    requests: File,
    seen: HashSet<String>,
    last: Vec<String>,
    n: u64,
    started: Option<Instant>,
    output: Option<Vec<String>>,
}

impl Trace {
    /// The caller holds the session lock while recording.
    pub fn open(home: &Home, id: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Key {
            h: String,
        }
        let dir = trace_dir(home, id, true)?;
        let blobs = dir.join("blobs.jsonl");
        let requests = dir.join("requests.jsonl");
        let mut seen = HashSet::new();
        rows(&blobs, |row: Key| {
            seen.insert(row.h);
            Ok(())
        })?;
        let mut n = 0;
        let mut last = vec![];
        rows(&requests, |row: Value| {
            if row["kind"] == "request" {
                let r: Request = serde_json::from_value(row)?;
                r.update(&mut last)?;
                ensure!(r.n > n, "Request numbers are out of order");
                n = r.n;
            }
            Ok(())
        })?;
        Ok(Self {
            blobs: appender(&blobs)?,
            requests: appender(&requests)?,
            seen,
            last,
            n,
            started: None,
            output: None,
        })
    }

    fn put(&mut self, value: &Value) -> Result<String> {
        let text = serde_json::to_string(value)?;
        let h = sha(text.as_bytes());
        if !self.seen.contains(&h) {
            self.blobs
                .write_all(format!("{{\"h\":\"{h}\",\"v\":{text}}}\n").as_bytes())?;
            self.seen.insert(h.clone());
        }
        Ok(h)
    }

    fn put_all(&mut self, items: &[Value]) -> Result<Vec<String>> {
        items.iter().map(|v| self.put(v)).collect()
    }

    pub fn request(&mut self, turn: u64, body: &Value) -> Result<u64> {
        let key = ["input", "messages", "contents"]
            .into_iter()
            .find(|k| body[*k].is_array())
            .context("Missing model request item list")?;
        let items = body[key].as_array().context("Invalid request items")?;
        let hashes = self.put_all(items)?;
        let keep = hashes
            .iter()
            .zip(&self.last)
            .take_while(|(a, b)| a == b)
            .count();
        let mut frame = Value::Object(serde_json::Map::new());
        for (k, v) in body.as_object().context("Expected model request object")? {
            frame[k] = if k == key { json!(HOLE) } else { v.clone() };
        }
        let frame = self.put(&frame)?;
        // reqwest's .json() uses this exact compact UTF-8 serialization.
        let wire = serde_json::to_vec(body)?;
        let n = self.n.checked_add(1).context("Request counter overflow")?;
        append(
            &mut self.requests,
            &json!({
                "n":n,"kind":"request","ts":now(),"turn":turn,"frame":frame,"key":key,"keep":keep,
                "add":&hashes[keep..],"items":hashes.len(),"sha":sha(&wire),"bytes":wire.len()
            }),
        )?;
        self.last = hashes;
        self.n = n;
        self.started = Some(Instant::now());
        self.output = None;
        Ok(n)
    }

    pub fn output(&mut self, items: &[Value]) -> Result<()> {
        self.output = Some(self.put_all(items)?);
        Ok(())
    }

    // Failed handshakes have no wire payload or request number.
    pub fn connect_failed(
        &mut self,
        turn: u64,
        elapsed_ms: u128,
        reason: &'static str,
        status: Option<u16>,
    ) -> Result<()> {
        append(
            &mut self.requests,
            &json!({
                "kind":"connect_failed", "ts":now(), "turn":turn,
                "connect_ms":elapsed_ms, "error_type":reason, "status":status,
            }),
        )
    }

    pub fn outcome(
        &mut self,
        n: u64,
        ok: bool,
        status: Option<u16>,
        usage: Option<&Usage>,
        stats: &TransportStats,
    ) -> Result<()> {
        ensure!(
            n == self.n && self.started.is_some(),
            "Missing open trace request {n}"
        );
        let mut record = serde_json::to_value(stats)?;
        record["kind"] = json!("response");
        record["n"] = json!(n);
        record["ts"] = json!(now());
        record["ok"] = json!(ok);
        if let Some(start) = self.started.take() {
            record["latency_s"] = json!(start.elapsed().as_millis() as f64 / 1000.);
        }
        if let Some(status) = status {
            record["status"] = json!(status);
        }
        if let Some(usage) = usage {
            record["usage"] = serde_json::to_value(usage)?;
        }
        if let Some(output) = self.output.take() {
            record["output"] = json!(output);
        }
        append(&mut self.requests, &record)
    }

    pub fn edit(&mut self, turn: u64, when: &str, old: &[Value], new: &[Value]) -> Result<()> {
        let before = self.put_all(old)?;
        let after = self.put_all(new)?;
        let difference = |source: &[String], other: &[String]| {
            let other: HashSet<_> = other.iter().collect();
            source
                .iter()
                .filter(|h| !other.contains(*h))
                .cloned()
                .collect::<Vec<_>>()
        };
        append(
            &mut self.requests,
            &json!({
                "kind":"edit","ts":now(),"turn":turn,"when":when,"removed":difference(&before,&after),
                "added":difference(&after,&before),"after":after
            }),
        )
    }
}

#[derive(Deserialize)]
struct Request {
    n: u64,
    turn: u64,
    frame: String,
    key: String,
    keep: usize,
    add: Vec<String>,
    items: usize,
    bytes: usize,
    sha: String,
    #[serde(default)]
    cache_points: Vec<usize>,
}

type Blobs = HashMap<String, Value>;

impl Request {
    fn update(&self, hashes: &mut Vec<String>) -> Result<()> {
        ensure!(
            self.keep <= hashes.len() && self.keep.checked_add(self.add.len()) == Some(self.items),
            "Invalid item chain at request {}",
            self.n
        );
        hashes.truncate(self.keep);
        hashes.extend_from_slice(&self.add);
        Ok(())
    }

    fn rebuild(&self, hashes: &[String], blobs: &Blobs) -> Result<Value> {
        let get = |key: &str| {
            blobs
                .get(key)
                .cloned()
                .with_context(|| format!("Missing trace blob {key}"))
        };
        let mut body = get(&self.frame)?;
        ensure!(
            body[&self.key] == HOLE,
            "Invalid frame for request {}",
            self.n
        );
        let mut items = hashes.iter().map(|h| get(h)).collect::<Result<Vec<_>>>()?;
        // Older Anthropic frames stored moving cache breakpoints separately.
        for &point in &self.cache_points {
            let last = items
                .get_mut(point)
                .and_then(|i| i.get_mut("content"))
                .and_then(Value::as_array_mut)
                .and_then(|v| v.last_mut())
                .and_then(Value::as_object_mut)
                .context("Invalid trace cache point")?;
            last.insert("cache_control".into(), json!({"type":"ephemeral"}));
        }
        body[&self.key] = Value::Array(items);
        Ok(body)
    }

    fn matches(&self, body: &Value) -> Result<bool> {
        let wire = serde_json::to_vec(body)?;
        if wire.len() == self.bytes {
            return Ok(sha(&wire) == self.sha);
        }
        // A session started in Python used json.dumps on the wire. Its
        // byte count and hash include spaces and ASCII Unicode escapes.
        let mut legacy = Vec::new();
        body.serialize(&mut serde_json::Serializer::with_formatter(
            &mut legacy,
            PythonJson,
        ))?;
        Ok(legacy.len() == self.bytes && sha(&legacy) == self.sha)
    }
}

struct PythonJson;

impl serde_json::ser::Formatter for PythonJson {
    fn begin_array_value<W: ?Sized + Write>(
        &mut self,
        out: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first { Ok(()) } else { out.write_all(b", ") }
    }

    fn begin_object_key<W: ?Sized + Write>(
        &mut self,
        out: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        self.begin_array_value(out, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, out: &mut W) -> std::io::Result<()> {
        out.write_all(b": ")
    }

    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        out: &mut W,
        text: &str,
    ) -> std::io::Result<()> {
        for unit in text.encode_utf16() {
            if unit < 0x7f {
                out.write_all(&[unit as u8])?;
            } else {
                write!(out, "\\u{unit:04x}")?;
            }
        }
        Ok(())
    }

    fn write_f64<W: ?Sized + Write>(&mut self, out: &mut W, value: f64) -> std::io::Result<()> {
        let number = format!("{value:?}");
        if let Some((mantissa, exponent)) = number.split_once('e')
            && let Ok(exp) = exponent.parse::<i32>()
        {
            return write!(out, "{mantissa}e{exp:+03}");
        }
        out.write_all(number.as_bytes())
    }
}

fn outcome(record: Option<&Value>) -> String {
    let Some(row) = record else {
        return "no outcome (cut short)".into();
    };
    let mut summary = if row["ok"] == true {
        let usage = &row["usage"];
        format!(
            "ok · {} in, {} out",
            grouped(usage["input_tokens"].as_u64().unwrap_or(0)),
            grouped(usage["output_tokens"].as_u64().unwrap_or(0))
        )
    } else if let Some(status) = row["status"].as_u64() {
        format!("failed: {status}")
    } else {
        format!(
            "failed: {}",
            row["error_type"].as_str().unwrap_or("no answer")
        )
    };
    for (key, label) in [("connect_ms", "connect"), ("first_event_ms", "first event")] {
        if let Some(ms) = row[key].as_u64() {
            summary.push_str(&format!(" · {label} {ms}ms"));
        }
    }
    summary
}

pub fn show(
    home: &Home,
    id: &str,
    request: Option<u64>,
    verify: bool,
    output: Option<&Path>,
) -> Result<()> {
    ensure!(
        output.is_none() || request.is_some(),
        "--output requires --request"
    );
    let dir = trace_dir(home, id, false)?;
    let mut requests = Vec::<Request>::new();
    let mut outcomes = HashMap::new();
    let mut edits = Vec::new();
    let mut failed = 0;
    let mut failed_connections = 0;
    let mut last_failure = None;
    rows(&dir.join("requests.jsonl"), |row: Value| {
        match row["kind"].as_str() {
            Some("request") => requests.push(serde_json::from_value(row)?),
            Some("response") => {
                let n = row["n"].as_u64().context("Missing response number")?;
                if row["ok"] != true {
                    failed += 1;
                }
                outcomes.insert(n, row);
            }
            Some("connect_failed") => {
                failed_connections += 1;
                last_failure = Some(row);
            }
            Some("edit") => edits.push(row),
            _ => {}
        }
        Ok(())
    })?;
    if !verify
        && request.is_none()
        && let Some(row) = last_failure
    {
        println!(
            "{id} · failed connections: {failed_connections} · last on turn {}: {}",
            row["turn"],
            outcome(Some(&row))
        );
        if requests.is_empty() {
            return Ok(());
        }
    }
    let last = requests
        .last()
        .with_context(|| {
            format!("{id} has no call trace: sessions record one from this version of Freehand on.")
        })?
        .n;
    if !verify && request.is_none() {
        let bytes = dir.join("requests.jsonl").metadata()?.len()
            + dir.join("blobs.jsonl").metadata()?.len();
        println!(
            "{id} · {} requests ({failed} failed) · {} context edits · trace {:.1} MB",
            requests.len(),
            edits.len(),
            bytes as f64 / 1e6
        );
        println!("   #  turn  items   new  outcome");
        let mut edits = edits.iter().peekable();
        for r in requests {
            while let Some(edit) =
                edits.next_if(|e| e["turn"].as_u64().is_some_and(|turn| turn < r.turn))
            {
                let count = |k: &str| edit[k].as_array().map_or(0, Vec::len);
                println!(
                    "      edit ({}): {} items removed, {} written, {} in the transcript after it",
                    edit["when"].as_str().unwrap_or(""),
                    count("removed"),
                    count("added"),
                    count("after")
                );
            }
            println!(
                "{:>4}  {:>4}  {:>5}  {:>4}  {}",
                r.n,
                r.turn,
                r.items,
                r.add.len(),
                outcome(outcomes.get(&r.n))
            );
        }
        println!(
            "freehand trace ID --request N prints a request exactly as sent; --verify checks them all."
        );
        return Ok(());
    }
    let mut blobs = Blobs::new();
    rows(&dir.join("blobs.jsonl"), |mut row: Value| {
        let h = row["h"]
            .as_str()
            .context("Invalid trace blob key")?
            .to_owned();
        let v = row.get_mut("v").context("Missing trace value")?.take();
        blobs.insert(h, v);
        Ok(())
    })?;
    let mut bad = vec![];
    let mut hashes = vec![];
    let mut previous = 0;
    for rec in &requests {
        ensure!(rec.n > previous, "Request numbers are out of order");
        previous = rec.n;
        rec.update(&mut hashes)?;
        if request.is_some_and(|n| n != rec.n) {
            continue;
        }
        let body = rec.rebuild(&hashes, &blobs)?;
        let matches = rec.matches(&body)?;
        if let Some(n) = request {
            let mut bytes = Vec::new();
            let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
            body.serialize(&mut serde_json::Serializer::with_formatter(
                &mut bytes, formatter,
            ))?;
            bytes.push(b'\n');
            if let Some(path) = output {
                write(path, &bytes)?;
                let warning = if matches {
                    ""
                } else {
                    " (it does NOT match the recorded hash)"
                };
                println!("Request {n} written to {}{warning}", path.display());
            } else {
                std::io::stdout().lock().write_all(&bytes)?;
            }
            return Ok(());
        }
        if !matches {
            bad.push(rec.n.to_string());
        }
    }
    if let Some(n) = request {
        bail!("No request {n}; this session has 1 to {last}.");
    }
    let summary = format!(
        "{} of {} requests rebuild exactly as sent",
        requests.len() - bad.len(),
        requests.len()
    );
    ensure!(
        bad.is_empty(),
        "{summary}; these do not: {}",
        bad.join(", ")
    );
    println!("{summary}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    #[test]
    fn lossless_requests_retries_edits_and_resume() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = Home(tmp.path().into());
        let body = json!({"model":"example","input":[{"role":"user","content":"🦀 ဗမာ"}, {"role":"developer","content":"a"}],"stream":true});
        let mut trace = Trace::open(&home, "run")?;
        let n = trace.request(1, &body)?;
        trace.outcome(n, false, Some(503), None, &TransportStats::default())?;
        let n = trace.request(1, &body)?;
        let reply = json!({"role":"assistant","content":"很长".repeat(4000)});
        trace.output(std::slice::from_ref(&reply))?;
        trace.outcome(
            n,
            true,
            Some(200),
            Some(&Usage {
                input_tokens: 1000,
                output_tokens: 123,
                ..Usage::default()
            }),
            &TransportStats::default(),
        )?;
        let before = body["input"].as_array().unwrap();
        trace.edit(1, "mid-turn", before, &before[..1])?;
        drop(trace);

        let dir = tmp.path().join("trace/run");
        assert_eq!(
            dir.join("blobs.jsonl").metadata()?.permissions().mode() & 0o077,
            0
        );
        let mut trace = Trace::open(&home, "run")?;
        let third = json!({"model":"example","messages":[before[0],reply],"stream":false});
        assert_eq!(trace.request(2, &third)?, 3);
        drop(trace);
        let mut log = Vec::new();
        rows(&dir.join("requests.jsonl"), |line: Value| {
            log.push(line);
            Ok(())
        })?;
        assert_eq!(log[0]["sha"], sha(&serde_json::to_vec(&body)?));
        assert_eq!(log[1]["status"], 503);
        assert_eq!(log[2]["keep"], 2);
        assert_eq!(log[2]["add"], json!([]));
        assert_eq!(outcome(Some(&log[3])), "ok · 1,000 in, 123 out");
        assert_eq!(log[3]["output"][0], sha(&serde_json::to_vec(&reply)?));
        assert_eq!(log[4]["removed"], json!([log[0]["add"][1]]));
        assert_eq!(log[5]["keep"], 1);
        assert_eq!(log[5]["add"], log[3]["output"]);
        assert_eq!(
            fs::read_to_string(dir.join("blobs.jsonl"))?.lines().count(),
            5
        );
        show(&home, "run", None, true, None)?;
        show(&home, "run", None, false, None)?;
        let export = tmp.path().join("body.json");
        show(&home, "run", Some(3), false, Some(&export))?;
        let rebuilt: Value = serde_json::from_slice(&fs::read(export)?)?;
        assert_eq!(serde_json::to_vec(&rebuilt)?, serde_json::to_vec(&third)?);
        Ok(())
    }

    #[test]
    fn corrupt_blob_fails_verification_and_missing_numbers_do_not_export() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = Home(tmp.path().into());
        let mut trace = Trace::open(&home, "example")?;
        trace.request(1, &json!({"input":["test"]}))?;
        drop(trace);
        let target = tmp.path().join("output.json");
        assert!(show(&home, "example", Some(2), false, Some(&target)).is_err());
        assert!(!target.exists());
        let blobs = tmp.path().join("trace/example/blobs.jsonl");
        let data = fs::read_to_string(&blobs)?;
        fs::write(blobs, data.replace("test", "fake"))?;
        assert!(show(&home, "example", None, true, None).is_err());
        Ok(())
    }

    #[test]
    fn truncated_final_line_does_not_swallow_the_next_request() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = Home(tmp.path().into());
        let mut trace = Trace::open(&home, "test")?;
        trace.request(1, &json!({"messages":[]}))?;
        trace.requests.write_all(b"{\"kind\":")?;
        drop(trace);
        let mut trace = Trace::open(&home, "test")?;
        assert_eq!(trace.request(2, &json!({"messages":["hello"]}))?, 2);
        show(&home, "test", None, true, None)?;
        Ok(())
    }

    #[test]
    fn legacy_cache_points_and_json_dumps_bytes() -> Result<()> {
        let wire=br#"{"messages": [{"content": [{"text": "\ud83e\udd80", "cache_control": {"type": "ephemeral"}}]}], "temperature": 1e-06}"#;
        let record: Request = serde_json::from_value(
            json!({"n":1,"turn":1,"key":"messages","items":1,
            "keep":0,"add":["item"],"frame":"frame","cache_points":[0],"sha":sha(wire),"bytes":wire.len()}),
        )?;
        let blobs = HashMap::from([
            ("frame".into(), json!({"messages":HOLE,"temperature":1e-6})),
            ("item".into(), json!({"content":[{"text":"🦀"}]})),
        ]);
        let body = record.rebuild(&record.add, &blobs)?;
        assert!(record.matches(&body)?);
        assert!(blobs["item"]["content"][0].get("cache_control").is_none());
        Ok(())
    }

    #[test]
    fn refuse_traversal_and_redirected_trace_logs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home = Home(tmp.path().into());
        assert!(Trace::open(&home, "../etc").is_err());
        fs::create_dir_all(tmp.path().join("trace/x"))?;
        let target = tmp.path().join("untouched");
        symlink(&target, tmp.path().join("trace/x/requests.jsonl"))?;
        assert!(Trace::open(&home, "x").is_err());
        assert!(!target.exists());
        Ok(())
    }
}
