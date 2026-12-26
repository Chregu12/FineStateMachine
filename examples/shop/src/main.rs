//! Adds a shop's own functions to the generic state machine server. The names
//! are used in `machines/purchase.yaml`.
use finestatemachine::{Call, EffectCall, EffectError, EffectResult, Fsm, OutboxMessage};
use serde_json::{json, Map, Value};

/// Guard: the total is within the limit given in the definition.
fn within_limit(call: &Call) -> Result<bool, String> {
    let limit = call.with.get("limit").and_then(Value::as_f64);
    let limit = limit.ok_or("within_limit needs the parameter `limit`")?;
    let total = call.context.get("total").and_then(Value::as_f64);
    Ok(total.is_some_and(|total| total <= limit))
}

/// Action: computes the total from quantity and unit price.
fn calc_total(call: &Call) -> Result<Map<String, Value>, String> {
    let number = |name: &str| call.context.get(name).and_then(Value::as_f64);
    let (Some(quantity), Some(price)) = (number("quantity"), number("unit_price")) else {
        return Err("quantity and unit_price are needed".to_string());
    };
    Ok(Map::from_iter([(
        "total".to_string(),
        json!(quantity * price),
    )]))
}

/// Field check: a very simple e-mail test.
fn email(value: &Value) -> Result<(), String> {
    match value.as_str().and_then(|text| text.split_once('@')) {
        Some((name, host)) if !name.is_empty() && host.contains('.') => Ok(()),
        _ => Err("is not an e-mail address".to_string()),
    }
}

/// Effect: this is where a payment provider would be called. `call.id` is the
/// same for every attempt and belongs into the provider's idempotency key.
async fn charge_card(call: EffectCall) -> EffectResult {
    if call.context.get("card") == Some(&json!("declined")) {
        return Err(EffectError::Fail("card declined".to_string()));
    }
    Ok(json!({ "receipt": format!("R-{}", call.id) }).into())
}

/// Target: receives the changes that name it in `notify`.
async fn audit(message: OutboxMessage) -> anyhow::Result<()> {
    println!("audit: {} {}", message.event_type, message.aggregate_id);
    Ok(())
}

fn shop() -> Fsm {
    Fsm::new()
        .guard("within_limit", within_limit)
        .action("calc_total", calc_total)
        .field_check("email", email)
        .effect("charge_card", charge_card)
        .target("audit", audit)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    shop().run().await
}
