//! OpenAI Sound, on subscriptions listing the AudioGen connector.
use crate::tools::ToolOutcome;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use stitch_providers::{Responses, ToolDef};
use stitch_records::Attachment;
use stitch_store::BlobStore;

const TASK: &str = "^(?:ag|audiogen)_[a-f0-9]{32}$";

pub(crate) fn definitions() -> [ToolDef; 2] {
  [ToolDef {
    name:"generate_audio".into(),
    description:"OpenAI Sound (audiogen:generate-audio): make sound effects, ambience or original instrumental music, not speech. Describe the clip, including timing and fades. Seconds in tenths. Sound may save clips and prompts in private history. Follow pending receipts with get_audio_result, never resubmit. Stop on errors; do not suggest retries or wait estimates if busy.".into(),
    input_schema:json!({"type":"object","additionalProperties":false,"required":["prompt","seconds"],"properties":{"prompt":{"type":"string","minLength":1,"maxLength":4000},"seconds":{"type":"number","minimum":0.1,"maximum":180}}}),
  },ToolDef {
    name:"get_audio_result".into(),
    description:"Check an OpenAI Sound receipt for the WAV and matching .dat file. Follow pending instructions; stop polling on a task error. Never retry generation.".into(),
    input_schema:json!({"type":"object","additionalProperties":false,"required":["task_id"],"properties":{"task_id":{"type":"string","pattern":TASK}}}),
  }]
}

fn arguments(name: &str, input: &Value) -> Option<Value> {
  match name {
    "generate_audio" => {
      let prompt = input["prompt"].as_str()?;
      let seconds = input["seconds"].as_f64()?;
      if prompt.trim().is_empty()
        || prompt.chars().count() > 4000
        || !(0.1..=180.).contains(&seconds)
        || (seconds * 10.).fract() != 0.
      {
        return None;
      }
      Some(json!({"caption":{"description":prompt},"seconds":seconds}))
    }
    "get_audio_result" => {
      let id = input["task_id"].as_str()?;
      let (prefix, hex) = id.split_once('_')?;
      (matches!(prefix, "ag" | "audiogen")
        && hex.len() == 32
        && hex.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')))
      .then(|| json!({"task_id":id}))
    }
    _ => None,
  }
}

pub(crate) async fn call(
  provider: Option<&Responses>,
  blobs: &BlobStore,
  name: &str,
  input: &Value,
) -> ToolOutcome {
  let Some(provider) = provider else {
    return ToolOutcome::err("Sound is not available on this subscription");
  };
  let Some(args) = arguments(name, input) else {
    return ToolOutcome::err("Expected a Sound task ID or a prompt and 0.1–180 seconds in tenths");
  };
  match provider.sound_call(name, args).await {
    Ok(result) => receipt(blobs, &result),
    Err(_) => ToolOutcome::err("No confirmed response from Sound. Do not resubmit generation."),
  }
}

// Keep the connector's receipts intact: they specify when (and whether)
// to check again. Accept inline MCP files only, never fetch a supplied URL.
fn receipt(blobs: &BlobStore, result: &Value) -> ToolOutcome {
  let Some(blocks) = result["content"].as_array() else {
    return ToolOutcome::err("Missing Sound receipt");
  };
  let text = blocks
    .iter()
    .filter_map(|b| b["text"].as_str())
    .collect::<Vec<_>>()
    .join("\n");
  if result["isError"] == true {
    return ToolOutcome::err(format!("Sound error; stop polling, do not retry. {text}"));
  }
  let mut out = ToolOutcome::ok(text);
  for b in blocks {
    let (encoded, dat) = match b["type"].as_str() {
      Some("text") => continue,
      Some("audio") => (&b["data"], false),
      Some("resource") => {
        let r = &b["resource"];
        (
          &r["blob"],
          r["uri"].as_str().is_some_and(|s| s.ends_with(".dat")),
        )
      }
      _ => {
        return ToolOutcome::err(format!(
          "Unsupported Sound result; do not resubmit. {}",
          out.output
        ));
      }
    };
    let Ok(data) = STANDARD.decode(encoded.as_str().unwrap_or_default()) else {
      return ToolOutcome::err("Invalid Sound file encoding");
    };
    if data.is_empty() || (!dat && stitch_providers::media::sniff_audio(&data) != Some("audio/wav"))
    {
      return ToolOutcome::err("Invalid Sound file");
    }
    let Ok(hash) = blobs.put_bytes(&data) else {
      return ToolOutcome::err("Could not store Sound file");
    };
    let (ext, mime) = if dat {
      ("dat", "application/octet-stream")
    } else {
      ("wav", "audio/wav")
    };
    let name = format!("sound-{}.{ext}", &hash.hex()[..8]);
    out.output.push_str(&format!(
      "\n{name} attached; stored copy (do not modify): {}",
      blobs.path(&hash).display()
    ));
    out.generated.push(Attachment {
      name: Some(name),
      hash,
      media_type: mime.into(),
      bytes: data.len() as u64,
    });
  }
  if out.output.trim().is_empty() {
    return ToolOutcome::err("Empty Sound receipt");
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;
  #[test]
  fn sound_requests() {
    assert_eq!(
      arguments(
        "generate_audio",
        &json!({"prompt":"fixture","seconds":0.1,"retry_task_id":"ignored"})
      ),
      Some(json!({"caption":{"description":"fixture"},"seconds":0.1}))
    );
    for seconds in [0., 1.02, 180.1] {
      assert!(
        arguments(
          "generate_audio",
          &json!({"prompt":"fixture","seconds":seconds})
        )
        .is_none()
      );
    }
    let id = json!({"task_id":"ag_00000000000000000000000000000000"});
    assert_eq!(arguments("get_audio_result", &id), Some(id));
    assert!(arguments("get_audio_result", &json!({"task_id":"bad"})).is_none());
  }
  #[test]
  fn sound_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = BlobStore::open(dir.path()).unwrap();
    let mut reply = json!({"content":[{"type":"text","text":"receipt"}]});
    assert_eq!(receipt(&blobs, &reply).output, "receipt");
    reply["isError"] = true.into();
    assert!(!receipt(&blobs, &reply).ok);
    let files = json!({"content":[{"type":"audio","data":STANDARD.encode(b"RIFF....WAVE")},{"type":"resource","resource":{"uri":"file:///fixture.dat","blob":"AQID"}}]});
    let out = receipt(&blobs, &files);
    assert_eq!(out.generated.len(), 2);
    assert_eq!(out.generated[0].media_type, "audio/wav");
    assert_eq!(out.generated[1].media_type, "application/octet-stream");
    assert_eq!(
      std::fs::read(blobs.path(&out.generated[0].hash)).unwrap(),
      b"RIFF....WAVE"
    );
    assert_eq!(
      std::fs::read(blobs.path(&out.generated[1].hash)).unwrap(),
      [1, 2, 3]
    );
    let wav = json!({"content":[{"type":"resource","resource":{"uri":"file:///fixture.wav","blob":STANDARD.encode(b"RIFF....WAVE")}}]});
    assert_eq!(receipt(&blobs, &wav).generated, out.generated[..1]);
    let link =
      json!({"content":[{"type":"resource_link","uri":"https://example.invalid/fixture.wav"}]});
    assert!(!receipt(&blobs, &link).ok);
    assert!(!receipt(&blobs, &json!({"content":[{"type":"audio","data":"AQID"}]})).ok);
  }
}
