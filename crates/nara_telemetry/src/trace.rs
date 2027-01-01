use std::io::{self, Write};
#[derive(Clone, Debug)]
#[cfg_attr(feature = "chrome", derive(serde::Serialize), serde(untagged))]
pub enum Argument {
    Text(String),
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Number(f64),
    Null,
}
#[derive(Debug)]
#[cfg_attr(feature = "chrome", derive(serde::Serialize))]
pub struct TraceEvent {
    pub name: String,
    pub cat: String,
    pub ph: char,
    pub pid: u32,
    pub tid: u32,
    pub ts: u64,
    #[cfg_attr(feature = "chrome", serde(skip_serializing_if = "Option::is_none"))]
    pub dur: Option<u64>,
    #[cfg_attr(feature = "chrome", serde(serialize_with = "arguments"))]
    pub args: Vec<(String, Argument)>,
}
pub trait TelemetrySink {
    fn consume(&mut self, event: &TraceEvent) -> io::Result<()>;
    fn finish(self) -> io::Result<()>;
}
pub struct ChromeTrace<W> {
    out: W,
    first: bool,
}
impl<W: Write> ChromeTrace<W> {
    pub fn new(mut out: W) -> io::Result<Self> {
        out.write_all(br#"{"traceEvents":["#)?;
        Ok(Self { out, first: true })
    }
}
impl<W: Write> TelemetrySink for ChromeTrace<W> {
    fn consume(&mut self, event: &TraceEvent) -> io::Result<()> {
        if !self.first {
            self.out.write_all(b",")?;
        }
        self.first = false;
        #[cfg(feature = "chrome")]
        serde_json::to_writer(&mut self.out, event)?;
        #[cfg(not(feature = "chrome"))]
        event.write_json(&mut self.out)?;
        Ok(())
    }
    fn finish(mut self) -> io::Result<()> {
        self.out.write_all(br#"],"displayTimeUnit":"ms"}"#)?;
        self.out.flush()
    }
}
// The app's standalone profiling feature has no JSON dependency.
#[cfg(not(feature = "chrome"))]
impl TraceEvent {
    fn write_json(&self, out: &mut impl Write) -> io::Result<()> {
        fn string(out: &mut impl Write, s: &str) -> io::Result<()> {
            write!(out, "\"")?;
            for c in s.chars() {
                match c {
                    '"' | '\\' => write!(out, "\\{c}")?,
                    '\u{8}' => write!(out, "\\b")?,
                    '\u{c}' => write!(out, "\\f")?,
                    '\n' => write!(out, "\\n")?,
                    '\t' => write!(out, "\\t")?,
                    '\r' => write!(out, "\\r")?,
                    c if c.is_control() => write!(out, "\\u{:04x}", c as u32)?,
                    _ => write!(out, "{c}")?,
                }
            }
            write!(out, "\"")
        }
        out.write_all(br#"{"name":"#)?;
        string(out, &self.name)?;
        out.write_all(br#","cat":"#)?;
        string(out, &self.cat)?;
        out.write_all(br#","ph":"#)?;
        string(out, self.ph.encode_utf8(&mut [0; 4]))?;
        write!(
            out,
            r#","pid":{},"tid":{},"ts":{}"#,
            self.pid, self.tid, self.ts
        )?;
        if let Some(d) = self.dur {
            write!(out, r#","dur":{d}"#)?;
        }
        out.write_all(br#","args":{"#)?;
        for (i, (k, v)) in self.args.iter().enumerate() {
            if i > 0 {
                out.write_all(b",")?
            }
            string(out, k)?;
            out.write_all(b":")?;
            match v {
                Argument::Text(s) => string(out, s)?,
                Argument::Bool(v) => write!(out, "{v}")?,
                Argument::Signed(v) => write!(out, "{v}")?,
                Argument::Unsigned(v) => write!(out, "{v}")?,
                Argument::Number(v) if v.is_finite() => write!(out, "{v}")?,
                _ => out.write_all(b"null")?,
            }
        }
        out.write_all(b"}}")
    }
}

#[cfg(feature = "chrome")]
fn arguments<S: serde::Serializer>(args: &[(String, Argument)], s: S) -> Result<S::Ok, S::Error> {
    s.collect_map(args.iter().map(|(k, v)| (k, v)))
}
