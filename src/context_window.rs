//! Request budgets use the loaded model's window, never a fixed chat length.
use serde_json::{json, Value};

pub fn model_window(model: &Value) -> Option<usize> {
    ["/meta/n_ctx", "/n_ctx", "/context_length", "/context_window", "/max_context_length", "/max_model_len"]
        .iter().filter_map(|key|model.pointer(key)).filter_map(|value|value.as_u64()
            .or_else(||value.as_str().and_then(|text|text.parse().ok())))
        .filter(|value|*value > 0).next().and_then(|value|usize::try_from(value).ok())
}

/// Convert chat/tool messages to Strata's documented, non-generating token-count API.
pub fn count_request(payload: &Value) -> Value {
    let mut messages = Vec::new();
    let mut systems = Vec::new();
    for message in payload["messages"].as_array().into_iter().flatten() {
        let role = message["role"].as_str().unwrap_or("user");
        if role == "system" { systems.push(message["content"].as_str().unwrap_or("").to_owned());continue; }
        if role == "tool" {
            messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":message["tool_call_id"],"content":message["content"]}]}));
            continue;
        }
        let mut parts = Vec::new();
        if let Some(text) = message["content"].as_str().filter(|text|!text.is_empty()) { parts.push(json!({"type":"text","text":text})); }
        for part in message["content"].as_array().into_iter().flatten() {
            match part["type"].as_str() {
                Some("text") => parts.push(part.clone()),
                Some("image_url") => if let Some(url) = part["image_url"]["url"].as_str() {
                    if let Some((mime,data))=url.strip_prefix("data:").and_then(|url|url.split_once(";base64,")) {
                        parts.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}));
                    } else { parts.push(json!({"type":"image","source":{"type":"url","url":url}})); }
                },
                _ => {},
            }
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let args=call["function"]["arguments"].as_str().and_then(|args|serde_json::from_str::<Value>(args).ok()).unwrap_or_else(||json!({}));
            parts.push(json!({"type":"tool_use","id":call["id"],"name":call["function"]["name"],"input":args}));
        }
        messages.push(json!({"role":role,"content":parts}));
    }
    let tools: Vec<Value> = payload["tools"].as_array().into_iter().flatten().map(|tool| json!({
        "name":tool["function"]["name"],"description":tool["function"]["description"],"input_schema":tool["function"]["parameters"]})).collect();
    let mut request=json!({"model":payload["model"],"messages":messages});
    if !systems.is_empty() {request["system"]=json!(systems.join("\n\n"));}
    if !tools.is_empty() {request["tools"]=json!(tools);}
    request
}

/// Trim only at the real capacity. Preserve the current task and every tool-call/result pair.
pub fn fit_request(
    payload: &mut Value, window: usize, mut current_task: usize,
    mut count: impl FnMut(&Value) -> Result<usize, String>,
) -> Result<(usize, bool), String> {
    let reserve=(window/8).clamp(1,8192).min(window.saturating_sub(1));
    let budget=window.saturating_sub(reserve);
    let mut compacted=false;
    loop {
        let tokens=count(payload)?;
        if tokens <= budget { return Ok((tokens,compacted)); }
        let messages=payload["messages"].as_array_mut().ok_or("Missing messages")?;
        if current_task>1 {
            // Drop an entire old chat turn, including its assistant reply, from this request only.
            let mut end=2.min(current_task);
            while end<current_task && messages[end]["role"]!="user" {end+=1;}
            messages.drain(1..end);current_task-=end-1;compacted=true;continue;
        }
        let tail=messages.len().saturating_sub(3);
        let old=messages.iter_mut().take(tail).find(|message| message["role"]=="tool" &&
            message["content"].as_str().is_some_and(|text|text.len()>1200 && !text.starts_with("[Earlier tool result compacted]")));
        if let Some(message)=old {
            let original=message["content"].as_str().unwrap_or("");
            let value:Value=serde_json::from_str(original).unwrap_or(Value::Null);
            let summary=if value.is_object() {json!({"ok":value["ok"],"status":value["status"],"path":value["path"],"summary":value["summary"],"error":value["error"],"total_lines":value["total_lines"]}).to_string()}
                else {original.chars().take(600).collect::<String>()};
            message["content"]=json!(format!("[Earlier tool result compacted] {summary}\nRe-fetch the source if needed. The application retains verification outcomes separately."));
            compacted=true;continue;
        }
        return Err(format!("This request needs {tokens} prompt tokens, exceeding the loaded model's {window}-token window after reserving {reserve} tokens for its response. The current task and latest tool results were preserved. Reduce the current attachment/input or increase the server's context allocation."));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn configured_window_wins_over_training_maximum() {
        assert_eq!(model_window(&json!({"context_length":262144,"meta":{"n_ctx":65536}})),Some(65536));
        assert_eq!(model_window(&json!({"context_length":262144})),Some(262144));
        assert_eq!(model_window(&json!({"context_length":0})),None);
    }
    #[test]
    fn history_beyond_old_limits_is_kept_when_model_has_room() {
        let mut messages=vec![json!({"role":"system","content":"system"})];
        for _ in 0..40 {messages.push(json!({"role":"user","content":"x".repeat(1000)}));messages.push(json!({"role":"assistant","content":"answer"}));}
        messages.push(json!({"role":"user","content":"current task"}));
        let original=json!({"messages":messages});let mut payload=original.clone();
        let (_,changed)=fit_request(&mut payload,262144,81,|p|Ok(p.to_string().len()/4)).unwrap();
        assert!(!changed);assert_eq!(payload,original);
    }
    #[test]
    fn near_context_limit_drops_old_turns_but_preserves_task_and_protocol() {
        let mut payload=json!({"messages":[{"role":"system","content":"system"},
            {"role":"user","content":"x".repeat(3000)},{"role":"assistant","content":"old answer"},
            {"role":"user","content":"current task"},{"role":"assistant","tool_calls":[{"id":"one"}]},
            {"role":"tool","tool_call_id":"one","content":"result"}]});
        let (_,changed)=fit_request(&mut payload,1200,3,|p|Ok(p.to_string().len())).unwrap();
        assert!(changed);assert_eq!(payload["messages"][1]["content"],"current task");
        assert_eq!(payload["messages"][2]["tool_calls"][0]["id"],payload["messages"][3]["tool_call_id"]);
    }
    #[test]
    fn token_count_includes_system_tools_and_results() {
        let count=count_request(&json!({"model":"model","messages":[{"role":"system","content":"instructions"},
            {"role":"assistant","tool_calls":[{"id":"one","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]},
            {"role":"tool","tool_call_id":"one","content":"source"}],
            "tools":[{"function":{"name":"read_file","description":"Read","parameters":{"type":"object"}}}]}));
        assert_eq!(count["system"],"instructions");assert_eq!(count["messages"][0]["content"][0]["input"]["path"],"a.rs");
        assert_eq!(count["messages"][1]["content"][0]["tool_use_id"],"one");assert_eq!(count["tools"][0]["name"],"read_file");
    }
}

/// Exclude base64 image payload bytes from text-token estimates; vision tokens are separate.
pub fn estimate_size(payload: &Value) -> (usize,usize) {
    fn strip(value: &mut Value, images: &mut usize) {
        match value {
            Value::Object(object)=>{
                if object.get("type").is_some_and(|kind|kind=="image_url") {
                    *images+=1;object.insert("image_url".into(),json!({"url":"[image]"}));
                } else {for child in object.values_mut(){strip(child,images);}}
            }
            Value::Array(array)=>for child in array {strip(child,images);},
            _=>{},
        }
    }
    let mut payload=payload.clone();let mut images=0;strip(&mut payload,&mut images);
    (payload.to_string().len(),images)
}
