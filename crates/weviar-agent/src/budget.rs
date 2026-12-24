//! Per-origin, per-turn limits. A model step can produce several tool calls.
//! Count actual dispatch attempts separately, including summaries and failover.
use super::*;

pub fn default_turn_budget() -> Value {
    json!({"calls":64,"extra":16,"tokens":1_000_000})
}

pub fn turn_budget(value: &Value) -> Result<Value> {
    if value.is_null() {
        return Ok(default_turn_budget());
    }
    let field = |name: &str, max: u64| {
        value[name]
            .as_u64()
            .filter(|&v| v <= max)
            .context("每轮推理预算须为范围内的整数")
    };
    let calls = field("calls", 512)?;
    ensure!(calls > 0, "每轮至少需要一步推理");
    Ok(json!({"calls":calls,"extra":field("extra",256)?,"tokens":field("tokens",1_000_000_000)?}))
}

// Keep the counters monotonic when the user explicitly extends the same task.
pub(super) fn grant(s: &mut Value, cfg: &Value, answer_only: bool) -> Result<()> {
    let b = turn_budget(&cfg["turn_budget"])?;
    let calls = if answer_only { 1 } else { count(&b, "calls") };
    let tokens = count(&b, "tokens");
    s["limits"] = json!({
        "calls":count(s,"calls").saturating_add(calls),
        "attempts":count(s,"attempts").saturating_add(calls+count(&b,"extra")),
        "tokens":if tokens==0 {0}else{count(s,"tokens").saturating_add(tokens)}
    });
    s["answer_only"] = json!(answer_only);
    s["closing"] = Value::Null;
    s["last_cost"] = Value::Null;
    Ok(())
}

fn limits(s: &Value) -> Value {
    if s["limits"].is_object() {
        s["limits"].clone()
    } else {
        // Identify an old paused turn even before the first save after upgrade.
        json!({"calls":24,"attempts":32,"tokens":250000})
    }
}
fn hit(s: &Value, limits: &Value) -> Option<&'static str> {
    ["calls", "attempts", "tokens"]
        .into_iter()
        .find(|k| count(limits, k) > 0 && count(s, k) >= count(limits, k))
}
pub(super) fn exhausted(s: &Value) -> bool {
    hit(s, &limits(s)).is_some()
}
pub(super) fn check_turn(s: &Value) -> Result<()> {
    let limits = limits(s);
    if let Some(k) = hit(s, &limits) {
        let title = match k {
            "calls" => "推理步数",
            "attempts" => "请求次数",
            _ => "累计 Token",
        };
        bail!(
            "本轮{title}达到上限（{} / {}），进度已保留。",
            count(s, k),
            count(&limits, k)
        )
    }
    Ok(())
}
pub(super) fn report(s: &Value) -> Value {
    let limits = limits(s);
    json!({"limits":limits,"calls":count(s,"calls"),"attempts":count(s,"attempts"),"tokens":count(s,"tokens"),
        "estimated":s["estimated"]==true || s["limits"].is_null(),"hit":hit(s,&limits),"closing":s["closing"],
        "can_answer":matches!(text(&s["state"]),"Paused"|"Cancelled") && s["inflight"].is_null()
            && actions::pending(s).is_none() && count(s,"calls")>0})
}

// UTF-8 byte counts in context::estimate deliberately over-reserve context space.
// They are not token counts. Use provider usage first, then a labelled heuristic.
fn estimate(v: &Value) -> u64 {
    let raw = v.to_string();
    let ascii = raw.bytes().filter(u8::is_ascii).count();
    (raw.chars().count() - ascii + ascii.div_ceil(4)) as u64
}
fn input_tokens(messages: &[Value], tools: &[Value]) -> u64 {
    let mut total = tools.iter().map(estimate).sum::<u64>();
    for m in messages {
        if let Some(parts) = m["content"].as_array() {
            total += parts
                .iter()
                .map(|v| {
                    if v["type"] == "image_url" {
                        1024
                    } else {
                        estimate(v)
                    }
                })
                .sum::<u64>();
        } else {
            total += estimate(m)
        }
    }
    total
}
pub(super) fn charge(s: &mut Value, out: &Value, messages: &[Value], tools: &[Value]) {
    let usage = &out["usage"];
    let actual = usage["total_tokens"]
        .as_u64()
        .filter(|v| *v > 0)
        .or_else(|| {
            Some(
                usage["prompt_tokens"]
                    .as_u64()?
                    .saturating_add(usage["completion_tokens"].as_u64()?),
            )
        })
        .filter(|v| *v > 0);
    let cost = actual.unwrap_or_else(|| {
        s["estimated"] = json!(true);
        input_tokens(messages, tools).saturating_add(estimate(&out["message"]))
    });
    s["tokens"] = json!(count(s, "tokens").saturating_add(cost));
    s["last_cost"] = json!(cost);
}

// With one dispatch left, report the evidence instead of planning more work.
// Token figures are reported after each response. Allow for the next round trip.
pub(super) fn closing(
    s: &Value,
    config: &Value,
    messages: &[Value],
    tools: &[Value],
) -> Option<&'static str> {
    if s["answer_only"] == true {
        return Some("answer");
    }
    let l = limits(s);
    if count(&l, "calls").saturating_sub(count(s, "calls")) <= 1 {
        return Some("calls");
    }
    if count(&l, "attempts").saturating_sub(count(s, "attempts")) <= 1 {
        return Some("attempts");
    }
    let tokens = count(&l, "tokens");
    if tokens != 0 {
        let expected = input_tokens(messages, tools)
            .max(count(s, "last_cost"))
            .saturating_add(count(config, "max_tokens"));
        if tokens.saturating_sub(count(s, "tokens")) <= expected.saturating_mul(2) {
            return Some("tokens");
        }
    }
    None
}
pub(super) fn can_summarize(s: &Value, config: &Value) -> bool {
    let l = limits(s);
    count(&l, "attempts").saturating_sub(count(s, "attempts")) >= 3
        && closing(s, config, &[], &[]).is_none()
        && (count(&l, "tokens") == 0
            || count(&l, "tokens").saturating_sub(count(s, "tokens")) > count(config, "window"))
}

pub(super) fn answer_prompt(messages: &[Value]) -> Vec<Value> {
    let mut prompt = messages.to_vec();
    if let Some(header) = prompt.first_mut().filter(|m| m["role"] == "system") {
        header["content"]=json!(format!("{}\n本次只回答用户。不要调用工具或再拟计划。根据已有结果先给结论，说明哪些事实无法确认、哪些操作没有完成。",text(&header["content"])));
    }
    prompt
}
