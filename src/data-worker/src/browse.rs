use futures_util::StreamExt;
use pigeon_ingest::{browse_call::{self, Op}, protocol};
use serde_json::json;
use worker::{Env, Request, Response, Result};

use crate::{browse_file, browse_projection, browse_run, json_answer, now_ms};

fn quiet_not_found() -> Result<Response> {
    Response::empty().map(|response| response.with_status(404))
}

pub(crate) async fn fetch(env: &Env, req: &mut Request) -> Result<Response> {
    let Some(signature) = req.headers().get(protocol::SIGNATURE_HEADER)? else {
        return quiet_not_found();
    };
    let mut input = Vec::new();
    let mut stream = req.stream()?;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.len() > browse_call::MAX_REQUEST - input.len() {
            return quiet_not_found();
        }
        input.extend_from_slice(&chunk);
    }
    let key = env.secret("DATA_KEY")?.to_string();
    if protocol::verify(&signature, "POST", browse_call::PATH, &input, key.as_bytes(), now_ms()).is_err() {
        return quiet_not_found();
    }
    let Ok(request) = serde_json::from_slice::<browse_call::Request>(&input) else {
        return json_answer(400, json!({"error":"Invalid browse request."}));
    };
    if !request.valid_for(&env.var("INSTANCE")?.to_string()) {
        return quiet_not_found();
    }
    let arguments = request.arguments;
    let answer = match request.op {
        Op::Tree => browse_projection::tree(env, arguments).await.and_then(|data| Response::from_json(&data)),
        Op::Stats => browse_projection::stats(env, arguments).await.and_then(|data| Response::from_json(&data)),
        Op::File => browse_file::file(env, arguments).await.and_then(|data| Response::from_json(&data)),
        Op::RunEntries => browse_run::entries(env, arguments).await,
    };
    let Ok(mut response) = answer else {
        return json_answer(422, json!({"error":"The browse projection is unavailable or the query is invalid. Check the parameters and current Data Worker plan."}));
    };
    let status = response.status_code();
    if !(200..300).contains(&status) {
        return json_answer(status, json!({"error":"The catalog could not read this scope."}));
    }
    let bytes = response.bytes().await?;
    if bytes.len() > browse_call::MAX_RESPONSE {
        return json_answer(413, json!({"error":"The catalog page is too large. Use a smaller page."}));
    }
    let mut response = Response::from_bytes(bytes)?;
    response.headers_mut().set("Content-Type", "application/json")?;
    response.headers_mut().set("Cache-Control", "private, no-store")?;
    Ok(response)
}
