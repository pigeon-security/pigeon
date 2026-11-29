//! Instance-owned Scaleway compute broker. Its provider credential is never returned.
use pigeon_cloud::scaleway_ingest::{self, ServerCreate};
use pigeon_core::secrets_store;
use pigeon_ingest::{
    protocol,
    scaleway::{
        self, BROKER_PATH, BrokerLaunch, BrokerRun, BrokerStatus, ComputeCommand, ComputePin,
    },
};
use serde_json::json;
use worker::{Conditional, Env, Request, Response, Result};

use crate::{fail, json_answer, managed_dest::bounded_body, now_ms};

async fn credential(env: &Env, pin: &ComputePin) -> Result<String> {
    let instance = env.var("INSTANCE")?.to_string();
    let binding = pin
        .binding(&instance)
        .ok_or_else(|| fail("invalid Scaleway credential pin"))?;
    let store = env
        .secret_store(&binding)
        .map_err(|_| fail("the selected Scaleway credential generation is not bound"))?;
    let value = secrets_store::read(&store)
        .await?
        .ok_or_else(|| fail("the selected Scaleway credential is unavailable"))?;
    let (project, key) = scaleway::scaleway_parts(&value).map_err(fail)?;
    if project != pin.project {
        return Err(fail("the Scaleway credential does not match its project"));
    }
    Ok(key)
}

pub async fn fetch(req: &mut Request, env: &Env) -> Result<Response> {
    let key = env.secret("DATA_KEY")?.to_string();
    let signature = req.headers().get(protocol::SIGNATURE_HEADER)?;
    let Some(body) = bounded_body(req, 12 * 1024).await? else {
        return json_answer(413, json!({"error": "compute request too large"}));
    };
    let signed = signature.is_some_and(|signature| {
        protocol::verify(
            &signature,
            "POST",
            BROKER_PATH,
            &body,
            key.as_bytes(),
            now_ms(),
        )
        .is_ok()
    });
    if !signed {
        return json_answer(401, json!({"error": "unauthorized"}));
    }
    let Ok(command) = serde_json::from_slice(&body) else {
        return json_answer(400, json!({"error": "invalid Scaleway compute command"}));
    };
    let answer = match command {
        ComputeCommand::Check { pin, region } => check(env, pin, &region).await,
        ComputeCommand::Launch { launch: request } => {
            let origin = req.url()?.origin().ascii_serialization();
            launch(env, *request, &origin, key.as_bytes()).await
        }
        ComputeCommand::Status { run } => observe(env, &run, None).await,
        ComputeCommand::Cleanup {
            run,
            absent_after_ms,
        } => observe(env, &run, Some(absent_after_ms)).await,
    };
    // An `Err` would leave the Worker as a bare 500, hiding why the broker refused.
    // Its messages name no credential: those are read into values, never into errors.
    answer.or_else(|e| json_answer(502, json!({ "error": e.to_string() })))
}

async fn check(env: &Env, pin: ComputePin, region: &str) -> Result<Response> {
    if !scaleway::valid_region(region) {
        return json_answer(400, json!({"error": "invalid Scaleway region"}));
    }
    let Ok(secret) = credential(env, &pin).await else {
        return json_answer(
            409,
            json!({"error": "the approved Scaleway credential is not bound"}),
        );
    };
    // Its errors name the refused API and status only, never the credential.
    if let Err(e) =
        scaleway_ingest::check_project(&secret, &scaleway::zone(region), &pin.project).await
    {
        return json_answer(
            409,
            json!({"error": format!("the credential cannot list the Scaleway project: {e}")}),
        );
    }
    json_answer(
        200,
        json!({"project": pin.project, "generation": pin.generation, "launch_protocol": 1}),
    )
}

async fn launch(env: &Env, request: BrokerLaunch, origin: &str, key: &[u8]) -> Result<Response> {
    use pigeon_ingest::{
        container_job, managed_destination, manifest::SourceSpec, source_credentials,
    };

    let instance = env.var("INSTANCE")?.to_string();
    let now = now_ms();
    let job = &request.job;
    let run = &job.run;
    if job.instance != instance
        || !container_job::valid_run(run)
        || !container_job::valid_revision(&job.commit)
        || !job.keep_archives
        || !scaleway::valid_region(&request.region)
        || !managed_destination::valid_origin(origin)
        || request.source.origin != origin
        || request.destination.origin != origin
        || request.deadline_ms <= now
        || request.deadline_ms.saturating_sub(now) > 24 * 60 * 60_000
    {
        return Err(fail("invalid owned Scaleway launch scope"));
    }
    let source = source_credentials::authenticate(&request.source.grant, key, &instance, now)
        .filter(|grant| grant.run == *run && grant.expires_ms == request.deadline_ms)
        .ok_or_else(|| fail("the Scaleway source grant does not match its run"))?;
    managed_destination::verify(&request.destination.grant, key, &instance, now)
        .filter(|grant| {
            grant.run == *run
                && grant.dry_run == job.dry_run
                && grant.expires_ms >= request.deadline_ms
        })
        .ok_or_else(|| fail("the Scaleway destination grant does not match its run"))?;
    let (bound, _) = crate::source_credentials::open(env, &source.reference).await?;
    let SourceSpec::S3 {
        endpoint,
        region,
        bucket,
        prefix,
        ..
    } = &job.source
    else {
        return Err(fail("Scaleway needs an approved bucket source"));
    };
    if bound.provider != "scaleway"
        || bound.owner.as_deref() != Some(request.pin.project.as_str())
        || region != &request.region
        || region != &bound.region
        || bucket != &bound.bucket
        || bound.endpoint().as_ref() != Some(endpoint)
        || prefix != &source.prefix
        || !source.permits(&bound, prefix)
    {
        return Err(fail("the approved Scaleway source scope changed"));
    }
    let secret = credential(env, &request.pin).await?;
    let zone = scaleway::zone(&request.region);
    let data = env.bucket("DATA")?;
    let marker = scaleway::broker_run_key(run);
    let mut owned = BrokerRun {
        run: run.clone(),
        pin: request.pin,
        region: request.region,
        deadline_ms: request.deadline_ms,
        server: None,
        volumes: Vec::new(),
    };
    // A unique durable record admits only one provider create, even if delivery is replayed.
    let claimed = data
        .put(&marker, serde_json::to_vec(&owned)?)
        .only_if(Conditional {
            etag_does_not_match: Some("*".into()),
            ..Default::default()
        })
        .execute()
        .await?;
    if claimed.is_none() {
        return json_answer(
            409,
            json!({"error": "this Scaleway run was already admitted"}),
        );
    }
    let image = scaleway_ingest::scw_local_image(&secret, &zone).await?;
    // The Instance API cannot make an empty SBS volume: make the scratch volume through Block
    // Storage first, and own it before the server exists. A lost answer here is recovered by
    // cleanup through the volume's run-owned name.
    let volume = scaleway_ingest::scw_create_volume(
        &secret,
        &zone,
        &scaleway::scaleway_scratch_volume_body(job, &owned.pin.project),
    )
    .await?;
    let scratch = scaleway::scaleway_scratch_volume_id(&volume, job, &owned.pin.project, &zone)
        .ok_or_else(|| fail("Scaleway answered no matching scratch volume"))?;
    owned.volumes.push(scratch.clone());
    data.put(&marker, serde_json::to_vec(&owned)?)
        .execute()
        .await?;
    wait_available(&secret, &zone, &scratch).await?;
    let created = scaleway_ingest::scw_create(
        &secret,
        &zone,
        &scaleway::scaleway_server_body(job, &owned.pin.project, &image, &scratch),
    )
    .await?;
    let resources = match created {
        ServerCreate::Created(resources) => resources,
        ServerCreate::Refused(e) => {
            // No server was made, so the scratch volume is free now. Its ID stays owned
            // either way, and cleanup confirms its absence.
            let _ = scaleway_ingest::scw_remove_volume(&secret, &zone, &scratch).await;
            return Err(e);
        }
    };
    owned.server = Some(resources.server.clone());
    for id in resources.volumes {
        if !owned.volumes.contains(&id) {
            owned.volumes.push(id);
        }
    }
    data.put(&marker, serde_json::to_vec(&owned)?)
        .execute()
        .await?;
    if resources.scratch_volume.as_deref() != Some(scratch.as_str()) {
        return Err(fail(
            "the Scaleway server did not attach its scratch volume",
        ));
    }
    let scratch = scratch.as_str();
    let source_json = serde_json::to_string(&request.source)?;
    let destination_json = serde_json::to_string(&request.destination)?;
    let bootstrap = scaleway::owned_bootstrap(job, scratch, &source_json, &destination_json);
    scaleway_ingest::scw_user_data(&secret, &zone, &resources.server, &bootstrap).await?;
    scaleway_ingest::scw_action(
        &secret,
        &zone,
        &resources.server,
        &scaleway::scaleway_poweron(),
    )
    .await?;
    json_answer(
        200,
        serde_json::to_value(BrokerStatus {
            run: run.clone(),
            server: owned.server,
            state: None,
            volumes: owned.volumes,
            gone: false,
        })?,
    )
}

/// Wait for a new Block Storage volume to leave `creating` before attaching it.
async fn wait_available(secret: &str, zone: &str, volume: &str) -> Result<()> {
    for attempt in 0..20 {
        match scaleway_ingest::scw_volume_status(secret, zone, volume)
            .await?
            .as_deref()
        {
            Some("available") => return Ok(()),
            Some("creating") => {}
            Some(other) => {
                return Err(fail(format!(
                    "the Scaleway scratch volume is {}",
                    other
                        .chars()
                        .filter(char::is_ascii_lowercase)
                        .take(20)
                        .collect::<String>()
                )));
            }
            None => return Err(fail("the Scaleway scratch volume disappeared")),
        }
        if attempt < 19 {
            worker::Delay::from(std::time::Duration::from_millis(1_000)).await;
        }
    }
    Err(fail("the Scaleway scratch volume is still being created"))
}

async fn observe(env: &Env, run: &str, cleanup_after: Option<i64>) -> Result<Response> {
    if !pigeon_ingest::container_job::valid_run(run) {
        return json_answer(400, json!({"error": "invalid Scaleway run"}));
    }
    let Some(object) = env
        .bucket("DATA")?
        .get(scaleway::broker_run_key(run))
        .execute()
        .await?
    else {
        return json_answer(
            200,
            serde_json::to_value(BrokerStatus {
                run: run.into(),
                server: None,
                state: None,
                volumes: Vec::new(),
                gone: cleanup_after.is_some_and(|deadline| now_ms() >= deadline),
            })?,
        );
    };
    if object.size() > 4096 {
        return Err(fail("invalid Scaleway ownership record"));
    }
    let bytes = object
        .body()
        .ok_or_else(|| fail("missing Scaleway ownership record"))?
        .bytes()
        .await?;
    let mut owned: BrokerRun = serde_json::from_slice(&bytes)?;
    if owned.run != run
        || !scaleway::valid_region(&owned.region)
        || owned
            .server
            .as_deref()
            .is_some_and(|id| !scaleway::valid_project(id))
        || owned.volumes.iter().any(|id| !scaleway::valid_project(id))
    {
        return Err(fail("invalid Scaleway ownership record"));
    }
    let secret = credential(env, &owned.pin).await?;
    let zone = scaleway::zone(&owned.region);
    if owned.server.is_none()
        && let Some(found) =
            scaleway_ingest::scw_find_created(&secret, &zone, &owned.pin.project, run).await?
    {
        owned.server = Some(found.server);
        for id in found.volumes {
            if !owned.volumes.contains(&id) {
                owned.volumes.push(id);
            }
        }
        // The SBS root volume takes no run-owned name, so once cleanup deletes the server
        // only this record knows its ID: keep what the recovery found.
        env.bucket("DATA")?
            .put(scaleway::broker_run_key(run), serde_json::to_vec(&owned)?)
            .execute()
            .await?;
    }
    let state = match &owned.server {
        Some(server) => scaleway_ingest::scw_state(&secret, &zone, server).await?,
        None => None,
    };
    // An ambiguous create can take time to appear. Without an observed server ID,
    // confirm absence only after the original deadline.
    let gone =
        if cleanup_after.is_some() && (owned.server.is_some() || now_ms() >= owned.deadline_ms) {
            scaleway_ingest::cleanup(
                &secret,
                &zone,
                &owned.pin.project,
                run,
                owned.server.as_deref(),
                &mut owned.volumes,
            )
            .await?
        } else {
            false
        };
    json_answer(
        200,
        serde_json::to_value(BrokerStatus {
            run: owned.run,
            server: owned.server,
            state,
            volumes: owned.volumes,
            gone,
        })?,
    )
}
