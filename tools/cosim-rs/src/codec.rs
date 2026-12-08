//! Message codecs: how a message becomes a frame on a `Link` and back. The kernel speaks to a
//! node through one `Codec`; today that is `JsonLines` (csim's external-node protocol v1: one
//! JSON object per line). A binary fast path is another implementation of this trait, chosen
//! per node at hello; the kernel, the session log (always JSON) and the transports do not
//! change.

use crate::json;
use crate::value::{Obj, Value};

pub trait Codec {
    /// Appends the frame for `{"type":"step","t":t,"in":inputs}` to `out`.
    fn encode_step(&mut self, t: i64, inputs: &[Value], out: &mut Vec<u8>);
    /// Appends the frame for any other kernel message (hello, stop) to `out`.
    fn encode(&mut self, msg: &Obj, out: &mut Vec<u8>);
    /// The message in one received frame (a node's `done`).
    fn decode(&mut self, frame: &[u8]) -> Result<Value, String>;
    /// If the frame is the message's JSON text plus framing, where that text is in it (the
    /// session log then reuses it instead of writing the message again).
    fn json_range(&self, frame: &[u8]) -> Option<std::ops::Range<usize>>;
}

/// NDJSON, written exactly as kernel.py's `json.dumps(obj, separators=(",", ":")) + "\n"` and
/// read as its `json.loads(line)`.
#[derive(Default)]
pub struct JsonLines;

impl Codec for JsonLines {
    fn encode_step(&mut self, t: i64, inputs: &[Value], out: &mut Vec<u8>) {
        out.extend_from_slice(b"{\"type\":\"step\",\"t\":");
        json::write_i64(t, out);
        out.extend_from_slice(b",\"in\":[");
        for (i, ev) in inputs.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            json::write(ev, out);
        }
        out.extend_from_slice(b"]}\n");
    }

    fn encode(&mut self, msg: &Obj, out: &mut Vec<u8>) {
        json::write_obj(msg, out);
        out.push(b'\n');
    }

    fn decode(&mut self, frame: &[u8]) -> Result<Value, String> {
        if let Err(e) = std::str::from_utf8(frame) {
            return Err(format!(
                "'utf-8' codec can't decode byte 0x{:02x} in position {}: invalid start byte",
                frame[e.valid_up_to()],
                e.valid_up_to()
            ));
        }
        json::parse(frame).map_err(|e| e.describe(frame))
    }

    fn json_range(&self, frame: &[u8]) -> Option<std::ops::Range<usize>> {
        Some(0..frame.len() - frame.ends_with(b"\n") as usize)
    }
}
