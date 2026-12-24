use anyhow::{Result,Context,ensure};
use agentranch::{config::{Config,Actor,Mode,valid_id},core::{store::Store,controller::ControlService,service::{ServiceOptions,ServiceHandle,UiCommand,Readiness},mcp,ssh_gateway::{GatewayRequest,SshWorkerTransport}}};
use std::{path::{Path,PathBuf},io::Read,sync::Arc,time::{Duration,Instant}};
use serde_json::json;

fn owner_exec(args: &[String]) -> Result<()> {
    let path = PathBuf::from(option(args, "--config")?);
    agentranch::core::native_worker::run(&path)
}

fn owner_child(args: &[String]) -> Result<()> {
    agentranch::core::native_worker::fixed_child(&args[1..])
}
fn gateway_helper(args:&[String])->Result<PathBuf>{
    match args.iter().position(|value|value=="--helper").and_then(|index|args.get(index+1)) {
        Some(value)=>{
            let path=PathBuf::from(value);
            ensure!(path.is_absolute(),"--helper path must be absolute; relative paths are rejected");
            Ok(path)
        }
        None=>{
            let executable=std::env::current_exe().context("current executable path unavailable")?;
            let parent=executable.parent().context("current executable directory unavailable")?;
            Ok(parent.join("tools/paramiko_gateway.py"))
        }
    }
}

fn ssh_gateway(args:&[String])->Result<()> {
    let config_path=PathBuf::from(option(args,"--config")?);let request_path=PathBuf::from(option(args,"--request")?);let evidence=PathBuf::from(option(args,"--evidence-dir")?);
    let helper=gateway_helper(args)?;let key_stdin=args.iter().any(|value|value=="--key-stdin");
    ensure!(key_stdin,"--key-stdin is required; private key files are not supported");
    ensure!(!args.iter().any(|value|value=="--key-file"),"--key-file is forbidden; use --key-stdin");
    let mut key=Vec::new();std::io::stdin().lock().take(65537).read_to_end(&mut key)?;ensure!(key.len()<=65536,"private key exceeds 64KiB");
    let mut raw=Vec::new();std::fs::File::open(&request_path)?.take(131073).read_to_end(&mut raw)?;ensure!(raw.len()<=131072,"gateway request exceeds 128KiB");
    let request:GatewayRequest=serde_json::from_slice(&raw)?;std::fs::create_dir(&evidence)?;
    let mut manager=agentranch::core::ssh_manager::SshManager::open(&config_path)?;
    let mut transport=SshWorkerTransport::with_paramiko(manager.config().clone(),helper,key)?;
    let result=manager.execute_request_with_transport(&request,&mut transport,agentranch::core::native_worker::clock())?;
    std::fs::write(evidence.join("result.json"),serde_json::to_vec_pretty(&result)?)?;println!("{}",serde_json::to_string(&result)?);Ok(())
}

fn option(args:&[String],name:&str)->Result<String>{let i=args.iter().position(|s|s==name).context(format!("required {name}"))?;args.get(i+1).cloned().context("missing option value")}
/// Read-only run reattach (T5) for an interrupted project run. It queries the
/// worker's own ledger, fetches the recovered launch+terminal frames and replays
/// them through the same owner admission the live path uses -- it never builds a
/// `start`. Used by the T6 resume flow to bring an `unknown` run to `done`.
///
/// The ordinary-user SSH key is read from `--identity-file` (absolute path the
/// operator supplies); it is never placed on argv. The worker node key comes
/// from the gateway/controller config as usual. An optional `--python` selects
/// the bundled interpreter explicitly; otherwise the default (next to the running
/// executable) is used, which is correct for the shipped `aw-cli.exe` beside
/// `runtime/`.
fn recover_run(args:&[String])->Result<()> {
    let gateway_path=PathBuf::from(option(args,"--config")?);
    let run_id=option(args,"--run-id")?;
    ensure!(valid_id(&run_id),"invalid run id");
    let identity_path=PathBuf::from(option(args,"--identity-file")?);
    ensure!(identity_path.is_absolute(),"--identity-file path must be absolute");
    let helper=gateway_helper(args)?;
    let mut private_key=Vec::new();
    std::fs::File::open(&identity_path)?.take(65537).read_to_end(&mut private_key)?;
    ensure!(!private_key.is_empty()&&private_key.len()<=65536,"identity file is empty or exceeds 64KiB");
    let mut manager=agentranch::core::ssh_manager::SshManager::open(&gateway_path)?;
    let mut transport=match args.iter().position(|value|value=="--python").and_then(|index|args.get(index+1)) {
        Some(value)=>{
            let interpreter=PathBuf::from(value);
            ensure!(interpreter.is_absolute(),"--python path must be absolute");
            agentranch::core::ssh_gateway::SshWorkerTransport::with_paramiko_runtime(manager.config().clone(),helper,interpreter,private_key)?
        }
        None=>agentranch::core::ssh_gateway::SshWorkerTransport::with_paramiko(manager.config().clone(),helper,private_key)?,
    };
    let now=agentranch::core::native_worker::clock();
    let query=manager.reattach_query_with_transport(&run_id,&format!("recover-{run_id}"),&mut transport,now)?;
    let run=manager.takeover(&run_id,&query,agentranch::core::native_worker::clock())?;
    println!("{}",serde_json::to_string(&json!({"run_id":run.id,"status":run.status,"owner_admission":run.detail.get("owner_admission")}))?);
    Ok(())
}
fn load(path:&Path)->Result<Config>{let mut raw=Vec::new();std::fs::File::open(path)?.take(65537).read_to_end(&mut raw)?;ensure!(raw.len()<=65536,"configuration exceeds 64KiB");let c:Config=serde_json::from_slice(&raw)?;c.validate()?;Ok(c)}
fn open_control(path:&Path,cfg:&Config,actor:Actor)->Result<ControlService>{ensure!(cfg.role=="controller","controller config required");let base=path.parent().unwrap_or(Path::new("."));let nodes=cfg.load_nodes(base)?;let state=cfg.prepare_state(base)?;Ok(ControlService::new(Store::open(&state.join("controller.sqlite"),&cfg.deployment,&nodes)?,actor))}
fn local_check(state:PathBuf)->Result<()> {
 let options=ServiceOptions{mode:Mode::Local,state_dir:state,worker_exe:std::env::current_exe()?,gateway_key:None,gateway_model_token:None,remote_sessions:None};let mut handle=ServiceHandle::spawn(options,Arc::new(||{}))?;handle.try_submit(UiCommand::StartLocal).map_err(|e|anyhow::anyhow!("{e:?}"))?;
 let end=Instant::now()+Duration::from_secs(20);let mut dispatch_request=None;let mut run_id:Option<String>=None;let mut result=None;
 while Instant::now()<end {let snapshot=handle.snapshot();if snapshot.readiness==Readiness::NotReady{anyhow::bail!("local state unavailable; preserve ledger and inspect configuration")}
  if snapshot.readiness==Readiness::Ready&&dispatch_request.is_none(){dispatch_request=Some(handle.try_submit(UiCommand::Dispatch{template:"sum-native-v1".into()}).map_err(|e|anyhow::anyhow!("{e:?}"))?);}
  for reply in handle.drain_results(){let value=reply.result.map_err(|_|anyhow::anyhow!("local command rejected"))?;if Some(reply.request_id)==dispatch_request{run_id=Some(value["id"].as_str().context("dispatch run id missing")?.to_owned());}}
  if let Some(run)=snapshot.runs.iter().find(|r|Some(r.run.id.as_str())==run_id.as_deref()){if run.run.status=="done"{result=Some(json!({"mode":"local","simulated":true,"meaning":"native fixture only; no real AO/Reason/model","run_id":run.run.id,"report":run.run.detail["report"],"verification":run.run.detail["verification"]}));break;}ensure!(!matches!(run.run.status.as_str(),"failed"|"cancelled"),"current local fixture failed; historical reports do not satisfy this check");}
  std::thread::sleep(Duration::from_millis(15));
 }
 handle.stop();while Instant::now()<end&&handle.snapshot().readiness!=Readiness::Stopped{std::thread::sleep(Duration::from_millis(10));}
 println!("{}",result.context("local fixture timed out; uncertain task remains in ledger")?);Ok(())
}
/// `aw-cli --api <url|state-dir> <op>` — thin HTTP client for a running
/// `agentranchd` (M2). Ops:
///   `snapshot`                GET /v1/snapshot, print the published snapshot.
///   `send <kind> <args-json>` POST /v1/commands with `{kind,args}` (the same
///                             envelope the server decodes), then read /v1/events
///                             until the matching `command_result` and print it.
///
/// A `<url>` that is an `http://`/`https://` string is used directly; otherwise
/// the argument is treated as a state directory and `<dir>/api-endpoint.json`
/// names the live endpoint (written by the daemon). The client never opens the
/// backend's SQLite or config files — it only speaks the HTTP contract.
fn api_client(args:&[String])->Result<()> {
    let Some(target)=args.first() else { anyhow::bail!("--api requires a URL or state directory") };
    let op=args.get(1).map(String::as_str).context("--api requires an operation: snapshot | send")?;
    let base=resolve_api_base(target)?;
    let client=reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(30))
        .build().context("build http client")?;
    match op {
        "snapshot"=>{
            let body=client.get(format!("{base}/v1/snapshot")).send().context("GET /v1/snapshot")?
                .error_for_status().context("/v1/snapshot status")?.text()?;
            println!("{}",body.trim());
            Ok(())
        }
        "send"=>{
            let kind=args.get(2).context("send requires a command kind")?;
            // Args come from stdin when the 4th token is `-` (recommended for any
            // command carrying a secret, e.g. provision_worker's root_password /
            // model_token); argv is visible in the process list and shell history,
            // and the project's invariant is that secrets never ride argv.
            let args_json:serde_json::Value=match args.get(3).map(String::as_str) {
                Some("-")|None=>{
                    let mut raw=String::new();
                    std::io::stdin().lock().take(1_048_576).read_to_string(&mut raw)?;
                    serde_json::from_str(raw.trim()).context("stdin args must be a single JSON value")?
                }
                Some(inline)=>{
                    ensure!(!inline.to_ascii_lowercase().contains("password")&&!inline.to_ascii_lowercase().contains("token"),
                        "refusing secret-bearing inline args; pass `-` and send args JSON on stdin (argv is visible in the process list)");
                    serde_json::from_str(inline).context("args must be JSON")?
                }
            };
            let body=serde_json::to_vec(&json!({"kind":kind,"args":args_json}))?;
            // Subscribe from the current published head BEFORE submitting. A
            // cursor-less stream only answers a checkpoint, so if the receipt
            // were published in the window between acceptance and opening the
            // stream it would be silently missed; a replay cursor (`after=head`)
            // makes every later receipt — including one in that gap — arrive.
            let (instance,head)=api_cursor(&client,&base)?;
            let reader=api_open_events(&client,&base,&instance,head)?;
            let reply=client.post(format!("{base}/v1/commands"))
                .header("content-type","application/json").body(body).send().context("POST /v1/commands")?;
            let status=reply.status();
            let text=reply.text()?;
            anyhow::ensure!(status.is_success(),"command rejected ({status}): {text}");
            let accepted:serde_json::Value=serde_json::from_str(&text).context("accepted body")?;
            let request_id=accepted.get("request_id").and_then(|v|v.as_u64()).context("accepted reply missing request_id")?;
            // Read the already-open stream until the command_result for
            // request_id arrives.
            let result=api_wait_command_result(reader,request_id)?;
            println!("{}",serde_json::to_string(&result)?);
            Ok(())
        }
        other=>anyhow::bail!("unknown --api operation: {other} (snapshot | send)"),
    }
}

fn resolve_api_base(target:&str)->Result<String> {
    if target.starts_with("http://")||target.starts_with("https://") {
        return Ok(target.trim_end_matches('/').to_owned());
    }
    let dir=PathBuf::from(target);
    let path=dir.join("api-endpoint.json");
    let mut raw=Vec::new();
    std::fs::File::open(&path)?.take(65537).read_to_end(&mut raw)?;
    anyhow::ensure!(raw.len()<=65536,"api-endpoint.json exceeds 64KiB");
    let value:serde_json::Value=serde_json::from_slice(&raw).context("decode api-endpoint.json")?;
    anyhow::ensure!(value["schema"]=="api-endpoint/1","unexpected api-endpoint schema");
    let url=value["url"].as_str().context("api-endpoint url missing")?;
    anyhow::ensure!(url.starts_with("http://")||url.starts_with("https://"),"api-endpoint url is not an http origin");
    Ok(url.trim_end_matches('/').to_owned())
}

/// Read the published instance id and head sequence from `GET /v1/snapshot`.
/// The subscription cursor is taken from here so a receipt published between
/// this read and the `POST /v1/commands` is still replayed (its seq > head).
fn api_cursor(client:&reqwest::blocking::Client,base:&str)->Result<(String,u64)> {
    let reply=client.get(format!("{base}/v1/snapshot")).send().context("GET /v1/snapshot")?
        .error_for_status().context("/v1/snapshot status")?;
    let header=|name:&str|reply.headers().get(name).and_then(|v|v.to_str().ok()).map(str::to_owned);
    let instance=header("x-agentranch-instance").filter(|v|!v.is_empty()).context("/v1/snapshot missing instance id")?;
    let head=header("x-agentranch-seq").and_then(|v|v.parse::<u64>().ok()).context("/v1/snapshot missing sequence head")?;
    Ok((instance,head))
}

/// Open `GET /v1/events` at `after=head` and return the line reader. The
/// subscription is established before the command is submitted, so no receipt
/// can fall into the gap between acceptance and streaming.
fn api_open_events(client:&reqwest::blocking::Client,base:&str,instance:&str,head:u64)->Result<std::io::BufReader<reqwest::blocking::Response>> {
    let response=client.get(format!("{base}/v1/events?instance_id={instance}&after={head}"))
        .header("accept","text/event-stream").send().context("GET /v1/events")?
        .error_for_status().context("/v1/events status")?;
    Ok(std::io::BufReader::new(response))
}

/// Read the open `/v1/events` (SSE) stream until a `command_result` whose
/// `data.request_id` equals `request_id` arrives; return that `data`.
///
/// There is deliberately no wall-clock deadline. Acceptance is not completion,
/// and an accepted command may legitimately run long (provision_worker carries a
/// 120 s helper budget, project submit ~300 s), so a wall clock would report a
/// failure for work that is still progressing. The bound is instead idle: the
/// shared client's 30 s idle timeout is reset by the daemon's 15 s heartbeat, so
/// a live stream never trips it while a dead one errors within 30 s; a line cap
/// turns a pathological flood into a failure.
fn api_wait_command_result(reader:std::io::BufReader<reqwest::blocking::Response>,request_id:u64)->Result<serde_json::Value> {
    use std::io::BufRead;
    let mut event_name=String::new();
    let mut lines=0usize;
    for line in reader.lines() {
        lines+=1; anyhow::ensure!(lines<=1_000_000,"event stream exceeded line cap");
        let line=line.context("read sse line")?;
        if let Some(rest)=line.strip_prefix("event:") { event_name=rest.trim().to_owned(); continue; }
        if let Some(rest)=line.strip_prefix("data:") {
            if event_name=="command_result" {
                if let Ok(value)=serde_json::from_str::<serde_json::Value>(rest.trim()) {
                    // `data` is a CommandResponse: {request_id,result}|{request_id,error}.
                    if value.get("request_id").and_then(|v|v.as_u64())==Some(request_id) {
                        return Ok(value);
                    }
                }
            }
        }
        if line.is_empty() { event_name.clear(); }
    }
    anyhow::bail!("event stream ended before command_result for request {request_id}")
}

fn execute()->Result<()> {
 let args:Vec<String>=std::env::args().skip(1).collect();
 if args.first().map(String::as_str)==Some("--api") {
   return api_client(&args[1..]);
 }
 match args.first().map(String::as_str){
  Some("--identity") if args.len()==1=>{println!("{}",json!({"binary":"aw-cli","package":env!("CARGO_PKG_NAME"),"version":env!("CARGO_PKG_VERSION")}));Ok(())}
  Some("--capabilities") if args.len()==1=>{
   let linux=cfg!(target_os="linux");
   println!("{}",json!({"schema":"worker-capabilities/1","binary":"aw-cli","platform":std::env::consts::OS,
    "owner_exec_templates":if linux{vec!["sum-v1","project-work-v1"]}else{vec![]},
    "model_token_frame":if linux{Some("u32be-utf8/1")}else{None},
    "live_output":if linux{Some("AO-LIVE/1")}else{None}}));Ok(())
  }

  Some("owner-exec")=>owner_exec(&args),
  Some("owner-child")=>owner_child(&args),
  Some("ssh-gateway")=>ssh_gateway(&args),
  Some("recover-run")=>recover_run(&args),
  Some("fixture-worker")=>agentranch::adapters::process::fixture_worker(&args[1..]),
  Some("fixture-descendant") if args.len()==1=>loop{std::thread::sleep(Duration::from_secs(1));},
  Some("local-check")=>local_check(option(&args,"--state-dir")?.into()),
  Some("check")=>{let path=PathBuf::from(option(&args,"--config")?);let cfg=load(&path)?;let nodes=cfg.load_nodes(path.parent().unwrap_or(Path::new(".")))?;println!("{}",json!({"schema":"native-check/1","mode":cfg.mode,"role":cfg.role,"deployment":cfg.deployment,"configuration_valid":true,"nodes":nodes.len(),"active_probe":false,"external_readiness":"not_probed"}));Ok(())},
  Some("mcp")=>{let path=PathBuf::from(option(&args,"--config")?);let cfg=load(&path)?;let actor=std::env::var("AO_SESSION_ID").ok().filter(|s|valid_id(s)).map(Actor::AoSession);let controller=actor.map(|a|open_control(&path,&cfg,a)).transpose()?;mcp::serve(&mut std::io::stdin().lock(),&mut std::io::stdout().lock(),controller,cfg.mode==Mode::Local)},
  Some("controller")=>agentranch::core::runtime::controller(&PathBuf::from(option(&args,"--config")?),&load(&PathBuf::from(option(&args,"--config")?))?,args.iter().any(|s|s=="--once")),
  Some("runner")=>{
   let once=args.iter().any(|s|s=="--once");
   let stop_on_stdin=args.iter().any(|s|s=="--stop-on-stdin");
   ensure!(!(once&&stop_on_stdin),"runner control: --once and --stop-on-stdin are incompatible");
   let path=PathBuf::from(option(&args,"--config")?);let cfg=load(&path)?;
   if stop_on_stdin{agentranch::core::runtime::runner_with_stdin_stop(&path,&cfg)}
   else{agentranch::core::runtime::runner(&path,&cfg,once)}
  },

  Some("--help")|Some("help")=>{println!("aw-cli --identity\naw-cli --capabilities\naw-cli check --config FILE\naw-cli mcp --config FILE\naw-cli local-check --state-dir DIR\naw-cli runner --config FILE [--once | --stop-on-stdin]\naw-cli controller --config FILE [--once]\naw-cli owner-exec --config FILE\naw-cli owner-child sum-v1 SESSION\naw-cli ssh-gateway --config FILE --request FILE --evidence-dir DIR --helper FILE --key-stdin\naw-cli recover-run --config GATEWAY --run-id ID --identity-file SSHKEY --helper FILE [--python PYTHON]\naw-cli --api URL|STATE-DIR snapshot\naw-cli --api URL|STATE-DIR send KIND ARGS_JSON|-\n--api send with '-' reads args JSON from stdin (required for any secret-bearing\n  command such as provision_worker; inline argv carrying password/token is refused)\n--key-stdin: read one short-lived SSH private key from stdin; no private-key file is accepted\n--stop-on-stdin: first stdin frame must be stop LF or stop CRLF; stops local supervision only\ncontroller/runner real service: not ready until explicit adapter configuration");Ok(())},
  _=>anyhow::bail!("usage: aw-cli <check|mcp|local-check|controller|runner> (see --help)"),
 }
}
#[cfg(test)]
mod tests {
    use super::{gateway_helper, recover_run};

    #[test]
    fn explicit_relative_helper_is_rejected_without_cwd_rewrite() {
        let args = vec!["--helper".to_owned(), "tools/paramiko_gateway.py".to_owned()];
        let error = gateway_helper(&args).expect_err("relative helper must be rejected");
        assert!(error.to_string().contains("absolute"), "unexpected error: {error:#}");
    }

    #[test]
    fn recover_run_rejects_an_invalid_run_id_before_any_io() {
        // A run id that is not a valid id must be refused before opening the
        // gateway config or the identity file (no SSH, no filesystem need).
        let dir = std::env::temp_dir();
        let args = vec![
            "--config".to_owned(), dir.join("absent-gateway.json").display().to_string(),
            "--run-id".to_owned(), "bad id with spaces".to_owned(),
            "--identity-file".to_owned(), dir.join("absent-key").display().to_string(),
        ];
        let error = recover_run(&args).expect_err("invalid run id must be rejected");
        assert!(error.to_string().contains("invalid run id"), "unexpected error: {error:#}");
    }

    #[test]
    fn recover_run_requires_an_absolute_identity_file() {
        let args = vec![
            "--config".to_owned(), "gateway.json".to_owned(),
            "--run-id".to_owned(), "11111111-1111-4111-8111-111111111111".to_owned(),
            "--identity-file".to_owned(), "relative-key".to_owned(),
        ];
        let error = recover_run(&args).expect_err("relative identity path must be rejected");
        assert!(error.to_string().contains("absolute"), "unexpected error: {error:#}");
    }
}

fn main(){if let Err(e)=execute(){eprintln!("{e:#}");std::process::exit(2);}}
