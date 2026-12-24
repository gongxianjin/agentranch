//! Persistent document intake and user-controlled stage gates, backed by the native Store.
use anyhow::{Result,Context,ensure};
use crate::config::Actor;
use serde::{Serialize,Deserialize};
use serde_json::{Value,json};
use std::{path::{Path,PathBuf},io::{Read,Write}};
use sha2::{Digest,Sha256};
use rusqlite::{params,OptionalExtension,TransactionBehavior};
use super::{store::{Run,Store},service::{ApprovalView,DecisionKind,OfferedDecision,UiCommand},controller::{Decision,decide_with_binding}};
#[derive(Clone,Debug,Serialize,Deserialize)]
pub struct DocumentSnapshot{pub version:u32,pub filename:String,pub sha256:String,pub text:String,pub confirmed:bool}
#[derive(Clone,Debug,Serialize,Deserialize)]
pub struct TaskSnapshot{pub id:String,pub title:String,pub description:String,pub acceptance:String,pub review:String,pub reason:Option<String>}
#[derive(Clone,Debug,Serialize,Deserialize)]
pub struct ProjectActionSnapshot{pub id:String,pub kind:String,pub state:String,pub session:Option<String>,pub detail:String}
#[derive(Clone,Debug,Serialize,Deserialize)]
pub struct ProjectSnapshot{#[serde(default,skip_serializing_if="Option::is_none")]pub direct:Option<super::direct_work::Progress>,
 /// The file plan (§6.1) generated from the document's file table at import,
 /// editable before execution starts, and frozen into the step checkpoint.
 #[serde(default)]pub plan:Vec<super::direct_work::PlanStep>,
 pub id:String,pub name:String,pub phase:String,#[serde(default)] pub project_path:String,#[serde(default)] pub product_path:String,pub document:Option<DocumentSnapshot>,pub tasks:Vec<TaskSnapshot>,pub actions:Vec<ProjectActionSnapshot>,pub blockers:Vec<String>,pub can_confirm:bool,pub can_split:bool,pub can_start:bool,pub can_test:bool,pub can_repair:bool,pub can_accept:bool,
 /// §6.4 文档中途被改: a confirmed document version differs from the version
 /// the unfinished submission runs on; informational only, never blocking.
 #[serde(default)] pub newer_document:bool}
struct ProjectEngine{store:Store,reason:crate::adapters::reason::Reason,endpoint:String,roles:Vec<(crate::config::NodeRole,String)>,_lock:crate::config::ServiceLock,auto_handoff:bool}
impl ProjectEngine{
 fn open(path:&Path)->Result<Self>{let mut raw=Vec::new();std::fs::File::open(path)?.take(65537).read_to_end(&mut raw)?;ensure!(raw.len()<=65536,"configuration bound");let cfg:crate::config::Config=serde_json::from_slice(&raw)?;cfg.validate()?;ensure!(cfg.mode==crate::config::Mode::Real&&cfg.role=="controller","real Controller required");let base=path.parent().unwrap_or(Path::new("."));let nodes=cfg.load_nodes(base)?;let state=cfg.prepare_state(base)?;let lock=crate::config::ServiceLock::acquire(&state,"controller")?;let mut store=Store::open(&state.join("controller.sqlite"),&cfg.deployment,&nodes)?;store.probe_nodes(timestamp())?;let roles:Vec<(crate::config::NodeRole,String)>=crate::config::NodeRole::ALL.iter().filter_map(|role|cfg.node_for_role(*role).map(|id|(*role,id.to_owned()))).collect();let reason=crate::adapters::reason::Reason::new(cfg.reason_endpoint.context("Reason endpoint required")?)?;let endpoint=cfg.endpoint.context("controller endpoint required")?;Ok(Self{store,reason,endpoint,_lock:lock,roles,auto_handoff:cfg.auto_handoff})}
 /// Queue a stage's work, recording the role's node as the only eligible worker
 /// when the config binds that role. Assignment itself still runs through the
 /// engine tick (readiness probe → assign_next), so an unready role node keeps
 /// the run queued rather than being force-dispatched.
 fn dispatch(&mut self,actor:&crate::config::Actor,work:&super::project_work::ProjectWork,skills:&[super::skill_prompt::SkillPromptEntry],now:u64)->Result<Run>{
  let role=work.stage.role();
  let pinned=self.roles.iter().find(|(bound,_)|*bound==role).map(|(_,node)|node.as_str());
  Ok(self.store.dispatch_project_pinned(actor,work,skills,now,pinned)?)
 }
 fn tick(&mut self)->Result<()>{let now=timestamp();self.store.expire(now)?;let mut failed=false;match self.reason.inbox(&self.endpoint){Ok(messages)=>for(id,body)in messages{let accepted=(||->Result<()>{let m:super::protocol::Envelope=serde_json::from_str(&body)?;match self.store.receive(&m,now){Ok(_)=>{},Err(error)if error.is::<super::store::ObsoleteReady>()=>{},Err(error)=>return Err(error)}self.reason.delivered(&self.endpoint,&id)?;Ok(())})();if accepted.is_err(){failed=true;}},Err(_)=>failed=true};if failed{self.store.invalidate_readiness()?;anyhow::bail!("project transport unavailable; durable state retained");}self.store.refresh_probes(now)?;self.store.assign_next(now)?;for(id,destination,frame)in self.store.pending_outbox_raw(32)?{if super::runtime::forward_controller_outbox_entry(&mut self.store,&self.reason,&self.endpoint,&id,&destination,&frame,now).is_err(){failed=true;}}if failed{self.store.invalidate_readiness()?;}ensure!(!failed,"project transport unavailable; durable state retained");Ok(())}
}
fn timestamp()->u64{std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0,|v|v.as_secs())}
pub struct Projects{store:Store,items:Vec<ProjectSnapshot>,config:Option<PathBuf>,state:PathBuf,engine:Option<ProjectEngine>}
const TRANSPORT_BLOCKER:&str="真实项目 Reason/transport 不可用；readiness 已失效，保留既有名额且不自动重派 UNKNOWN";
fn busy(p:&ProjectSnapshot)->bool{p.actions.iter().any(|a|matches!(a.state.as_str(),"requested"|"running"|"unknown"|"report_pending_exit"))}
pub(super) fn artifact_parts(relative:&str)->Result<Vec<&str>>{ensure!(!relative.is_empty()&&relative.len()<=120&&relative.is_ascii()&&!relative.contains(['\\',':'])&&!relative.starts_with('/'),"unsafe artifact path");let parts:Vec<_>=relative.split('/').collect();ensure!(parts.len()<=8&&parts.iter().all(|part|!part.is_empty()&&*part!="."&&*part!=".."&&!part.ends_with(['.',' '])&&part.bytes().all(|b|b.is_ascii_alphanumeric()||b"._-".contains(&b))),"unsafe artifact path");Ok(parts)}
pub(super) fn owned_directory(path:&Path,root:&Path)->Result<PathBuf>{match std::fs::symlink_metadata(path){Ok(meta)=>{ensure!(meta.is_dir()&&!meta.file_type().is_symlink(),"managed directory must be regular");#[cfg(windows)]{use std::os::windows::fs::MetadataExt;ensure!(meta.file_attributes()&0x400==0,"managed directory reparse point forbidden");}},Err(error)if error.kind()==std::io::ErrorKind::NotFound=>{std::fs::create_dir(path)?},Err(error)=>return Err(error.into())}let canonical=path.canonicalize()?;ensure!(canonical.starts_with(root)&&canonical!=root,"managed directory escaped root");Ok(canonical)}
pub(super) fn regular_artifact_file(path:&Path,root:&Path)->Result<PathBuf>{let meta=std::fs::symlink_metadata(path)?;ensure!(meta.is_file()&&!meta.file_type().is_symlink(),"managed artifact must be regular");#[cfg(windows)]{use std::os::windows::fs::MetadataExt;ensure!(meta.file_attributes()&0x400==0,"managed artifact reparse point forbidden");}let canonical=path.canonicalize()?;ensure!(canonical.starts_with(root),"managed artifact escaped root");Ok(canonical)}
fn collect_artifact_files(path:&Path,root:&Path,files:&mut Vec<(String,Vec<u8>)>)->Result<()>{let meta=std::fs::symlink_metadata(path)?;ensure!(!meta.file_type().is_symlink(),"managed artifact link forbidden");if meta.is_dir(){for entry in std::fs::read_dir(path)?{collect_artifact_files(&entry?.path(),root,files)?;}return Ok(())}let canonical=regular_artifact_file(path,root)?;let relative=canonical.strip_prefix(root)?.to_string_lossy().replace('\\',"/");artifact_parts(&relative)?;let bytes=std::fs::read(&canonical)?;ensure!(bytes.len()<=32768,"managed artifact file too large");files.push((relative,bytes));Ok(())}
fn frozen_artifact(project:&ProjectSnapshot,state:&Path)->Result<super::project_work::FrozenInput>{let root=Path::new(&project.product_path).canonicalize()?;let state=state.canonicalize()?;ensure!(root.starts_with(&state),"managed product escaped state");let mut files=Vec::new();collect_artifact_files(&root,&root,&mut files)?;files.sort_by(|a,b|a.0.cmp(&b.0));ensure!(!files.is_empty(),"managed product has no artifact files");let total:usize=files.iter().map(|(_,bytes)|bytes.len()).sum();ensure!(total<=131072,"managed artifact manifest too large");let manifest=json!({"schema":"project-artifact-manifest/1","files":files.iter().map(|(path,bytes)|json!({"path":path,"size":bytes.len(),"sha256":hex::encode(Sha256::digest(bytes))})).collect::<Vec<_>>()});let text=serde_json::to_string(&manifest)?;Ok(super::project_work::FrozenInput{sha256:hex::encode(Sha256::digest(text.as_bytes())),text})}
fn frozen_spec(project:&ProjectSnapshot)->Result<super::project_work::FrozenInput>{let mut text=String::from("# Project checks\n");for task in &project.tasks{ensure!(!task.acceptance.trim().is_empty(),"task acceptance required for test specification");text.push_str("- ");text.push_str(&task.id);text.push_str(": ");text.push_str(&task.acceptance);text.push('\n');}ensure!(text.len()<=65536&&text.lines().count()>1,"nonempty project test specification required");Ok(super::project_work::FrozenInput{sha256:hex::encode(Sha256::digest(text.as_bytes())),text})}
fn verified_artifact_files(package:&Value,project:&ProjectSnapshot,action:&ProjectActionSnapshot)->Result<Vec<(String,Vec<u8>)>>{let document=project.document.as_ref().context("document absent")?;verify_package(package,&project.id,&action.id,document.version,&document.sha256)}
pub(super) fn verify_package(package:&Value,project_id:&str,action_id:&str,document_version:u32,document_sha256:&str)->Result<Vec<(String,Vec<u8>)>>{ensure!(package["schema"]=="project-artifact-package/1"&&package["project_id"]==project_id&&package["action_id"]==action_id,"artifact package identity mismatch");ensure!(package["document_version"]==document_version&&package["document_sha256"]==document_sha256,"artifact document identity mismatch");let files=package["files"].as_array().context("artifact package files missing")?;ensure!(!files.is_empty()&&files.len()<=32,"artifact package file count");let mut seen=std::collections::BTreeSet::new();let mut total=0usize;let mut verified=Vec::with_capacity(files.len());for file in files{let path=file["path"].as_str().context("artifact path missing")?;artifact_parts(path)?;ensure!(seen.insert(path.to_ascii_lowercase()),"duplicate artifact path");let size=file["size"].as_u64().context("artifact size missing")?;ensure!(size<=32768,"artifact file too large");total=total.checked_add(size as usize).context("artifact size overflow")?;ensure!(total<=32768,"artifact package too large");let encoded=file["content_hex"].as_str().context("artifact bytes missing")?;ensure!(encoded.len()<=65536&&encoded.len()%2==0,"artifact bytes bound");let bytes=hex::decode(encoded)?;ensure!(bytes.len() as u64==size,"artifact size mismatch");let digest=hex::encode(Sha256::digest(&bytes));ensure!(file["sha256"]==digest,"artifact hash mismatch");verified.push((path.into(),bytes));}Ok(verified)}
fn materialize_artifact(state:&Path,project:&ProjectSnapshot,action:&ProjectActionSnapshot,package:&Value)->Result<()>{let files=verified_artifact_files(package,project,action)?;let state=state.canonicalize()?;let product=owned_directory(Path::new(&project.product_path),&state)?;let action_root=owned_directory(&product.join(&action.id),&product)?;for(relative,bytes)in files{let parts=artifact_parts(&relative)?;let mut parent=action_root.clone();for part in &parts[..parts.len()-1]{parent=owned_directory(&parent.join(part),&action_root)?;}let target=parent.join(parts[parts.len()-1]);match std::fs::symlink_metadata(&target){Ok(meta)=>{ensure!(meta.is_file()&&!meta.file_type().is_symlink(),"artifact target must be regular");ensure!(std::fs::read(&target)?==bytes,"immutable artifact changed")},Err(error)if error.kind()==std::io::ErrorKind::NotFound=>{let mut file=std::fs::OpenOptions::new().write(true).create_new(true).open(&target)?;if let Err(error)=file.write_all(&bytes).and_then(|_|file.sync_all()){let _=std::fs::remove_file(&target);return Err(error.into())}},Err(error)=>return Err(error.into())}}Ok(())}
fn project(p:&mut ProjectSnapshot){let confirmed=p.document.as_ref().is_some_and(|d|d.confirmed);let idle=!busy(p)&&!p.direct.as_ref().is_some_and(|d|d.active.is_some()||d.pending_save.is_some());
 // §6.4 文档中途被改: an unfinished submission stays on its pinned version; the
 // page reports the newer confirmed version without blocking anything.
 p.newer_document=confirmed&&p.direct.as_ref().is_some_and(|d|d.unfinished_submission()
  &&p.document.as_ref().is_some_and(|current|d.version!=current.version||d.sha256!=current.sha256));
 p.can_confirm=idle&&p.document.as_ref().is_some_and(|d|!d.confirmed);p.can_split=idle&&confirmed;p.can_start=idle&&confirmed&&!p.tasks.is_empty()&&p.tasks.iter().all(|t|t.review=="approved")&&p.phase=="ready";p.can_test=idle&&p.phase=="developed";p.can_repair=idle&&p.phase=="test_failed";p.can_accept=idle&&p.phase=="awaiting_acceptance";}
impl Projects{
 pub fn open(state:&Path)->Result<Self> {let store=Store::open(&state.join("project-workflow/controller.sqlite"),"native-project-workflow",&[])?;store.db.execute_batch("CREATE TABLE IF NOT EXISTS projects(id TEXT PRIMARY KEY,body TEXT NOT NULL);CREATE TABLE IF NOT EXISTS project_documents(project TEXT NOT NULL,version INTEGER NOT NULL,body TEXT NOT NULL,PRIMARY KEY(project,version));CREATE TABLE IF NOT EXISTS project_settings(key TEXT PRIMARY KEY,value TEXT NOT NULL);CREATE TABLE IF NOT EXISTS direct_packages(project TEXT NOT NULL,version INTEGER NOT NULL,sha TEXT NOT NULL,position INTEGER NOT NULL,evidence TEXT NOT NULL,package TEXT NOT NULL,PRIMARY KEY(project,version,sha,position));")?;let mut items={let mut q=store.db.prepare("SELECT body FROM projects ORDER BY rowid")?;q.query_map([],|r|r.get::<_,String>(0))?.map(|r|Ok(serde_json::from_str::<ProjectSnapshot>(&r?)?)).collect::<Result<Vec<_>>>()?};for p in &mut items{project(p);}let config=store.db.query_row("SELECT value FROM project_settings WHERE key='config'",[],|r|r.get::<_,String>(0)).ok().map(PathBuf::from);Ok(Self{store,items,config,state:state.canonicalize()?,engine:None})}
 /// Mutable access to the underlying ledger for remote-session reconciliation.
 pub fn ledger(&mut self)->&mut Store{&mut self.store}
 fn managed_paths(&self,id:&str)->Result<(String,String)>{ensure!(uuid::Uuid::parse_str(id).is_ok(),"managed project UUID required");let projects=self.state.join("projects");let root=projects.join(id);let product=root.join("product");for path in [&projects,&root,&product]{match std::fs::symlink_metadata(path){Ok(m)=>ensure!(m.is_dir()&&!m.file_type().is_symlink(),"managed directory must not be a link or file"),Err(e)if e.kind()==std::io::ErrorKind::NotFound=>std::fs::create_dir(path)?,Err(e)=>return Err(e.into())}ensure!(path.canonicalize()?.starts_with(&self.state),"managed path escaped state root");}Ok((root.canonicalize()?.to_string_lossy().into(),product.canonicalize()?.to_string_lossy().into()))}
 fn remove_managed_project_dir(&self,id:&str)->Result<Vec<String>>{
  let mut cleared=Vec::new();
  if uuid::Uuid::parse_str(id).is_err(){return Ok(cleared);}
  let root=self.state.join("projects").join(id);
  match std::fs::symlink_metadata(&root){
   Ok(meta)=>{
    ensure!(meta.is_dir()&&!meta.file_type().is_symlink(),"managed project directory is a link or file; refusing to clear");
    let root=root.canonicalize()?;
    ensure!(root.starts_with(&self.state.join("projects")),"managed project path escaped state root");
    std::fs::remove_dir_all(&root)?;
    cleared.push(root.to_string_lossy().into_owned());
   },
   Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{},
   Err(error)=>return Err(error.into()),
  }
  Ok(cleared)
 }
 pub fn snapshots(&self)->Vec<ProjectSnapshot>{self.items.clone()}
 /// 删除前暂停：把该项目仍处于活动状态的 legacy action 标记为已暂停，
 /// 使随后的非强制删除不再被陈旧的“执行中”状态挡住。
 pub fn pause_unresolved_actions(&mut self,project_id:&str)->Result<()>{
  let Some(mut p)=self.items.iter().find(|p|p.id==project_id).cloned() else{return Ok(());};
  let mut changed=false;
  for action in &mut p.actions{
   if matches!(action.state.as_str(),"requested"|"running"|"unknown"|"report_pending_exit"){
    action.state="abandoned".into();
    action.detail="删除项目前暂停：任务已取消/放弃并释放名额".into();
    changed=true;
   }
  }
  if changed{self.save(p)?;}
  Ok(())
 }
 pub(super) fn direct_project(&self,id:&str)->Result<&ProjectSnapshot>{
  let project=self.items.iter().find(|p|p.id==id).context("unknown project")?;
  ensure!(project.phase=="confirmed" && project.tasks.is_empty() && !busy(project),"请先确认文档；已进入任务审核流程的项目必须在高级流程完成审核和开发");
  Ok(project)
 }
 pub(super) fn direct_db(&self)->&rusqlite::Connection{&self.store.db}
 pub(super) fn save_direct(&mut self,id:&str,progress:super::direct_work::Progress)->Result<()>{
  let mut p=self.direct_project(id)?.clone();
  p.direct=Some(progress);
  self.save(p)?;
  Ok(())
 }
 pub fn confirmed_document(&self,project_id:&str)->Result<super::project_work::ConfirmedDocument>{
  let project=self.items.iter().find(|project|project.id==project_id).context("unknown project")?;
  let document=project.document.as_ref().context("confirmed document required")?;
  ensure!(document.confirmed,"confirmed document required");
  ensure!(document.version>0&&!document.text.trim().is_empty(),"confirmed document is empty");
  ensure!(document.sha256==hex::encode(Sha256::digest(document.text.as_bytes())),"stored confirmed document hash mismatch");
  Ok(super::project_work::ConfirmedDocument{version:document.version,sha256:document.sha256.clone(),text:document.text.clone()})
 }
 fn project_run_actor(&self,run:&Run)->Result<Actor>{
  ensure!(run.template=="project-work-v1","project template required");
  let work:super::project_work::ProjectWork=serde_json::from_value(run.detail.get("project_work").context("project work missing")?.clone())?;
  work.validate()?;
  let projects:Vec<_>=self.items.iter().filter(|project|project.id==work.project_id).collect();
  ensure!(projects.len()==1,"project binding is ambiguous");
  let project=projects[0];
  ensure!(self.items.iter().flat_map(|project|&project.actions).filter(|action|action.id==work.action_id).count()==1,"project action binding is ambiguous");
  let action=project.actions.iter().find(|action|action.id==work.action_id).context("project action missing")?;
  ensure!(serde_json::to_value(&work.stage)?==action.kind,"project action stage mismatch");
  let document=project.document.as_ref().context("project document missing")?;
  ensure!(document.confirmed&&document.version==work.document.version&&document.sha256==work.document.sha256,"project document mismatch");
  let linked:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("action:{}",work.action_id)],|row|row.get(0)).context("project action link missing")?;
  let aliases:i64=self.store.db.query_row("SELECT count(*) FROM project_settings WHERE key LIKE 'action:%' AND value=?1",[&run.id],|row|row.get(0))?;
  ensure!(linked==run.id&&aliases==1,"project action link mismatch or ambiguous");
  let actor=Actor::Local(project.id.clone());
  ensure!(run.owner==actor,"project run owner mismatch");
  ensure!(run.session.is_some(),"project approval session missing");
  Ok(actor)
 }
 fn open_engine(&mut self)->Result<()>{
  if self.engine.is_none(){
   let path=self.config.clone().context("project host unavailable")?;
   self.engine=Some(ProjectEngine::open(&path).context("project host unavailable")?);
  }
  Ok(())
 }
 /// Queue one stage with the project's enabled skills resolved from the shared
 /// store. A binding that can no longer be satisfied (deleted version, private
 /// without confirmation, tampered SKILL.md, over budget) fails the action
 /// before any run is queued instead of quietly running without the skills the
 /// user enabled.
 fn dispatch_with_bound_skills(&mut self,actor:&Actor,work:&super::project_work::ProjectWork,now:u64)->Result<Run>{
  let skills=super::skills::resolve_project_injection(&self.state,&work.project_id).map_err(|error|anyhow::anyhow!("项目技能无法注入: {error}"))?;
  self.engine.as_mut().context("engine unavailable")?.dispatch(actor,work,&skills,now)
 }
 pub fn host_configured(&self)->bool{self.config.is_some()}
 pub fn node_readiness(&mut self,now:u64)->Result<Vec<super::store::NodeReadiness>>{self.open_engine()?;let engine=self.engine.as_mut().context("project host unavailable")?;engine.store.refresh_probes(now)?;engine.store.readiness(now)}
 pub fn has_run_link(&self,run_id:&str)->Result<bool>{
  Ok(self.store.db.query_row("SELECT EXISTS(SELECT 1 FROM project_settings WHERE key LIKE 'action:%' AND value=?1)",[run_id],|row|row.get(0))?)
 }
 fn approval_view(run:&Run,raw:&Value,now:u64)->Result<ApprovalView>{
  let offered=raw["offered"].as_array().context("approval decisions missing")?.iter().map(|value|{
   let id=value.as_str().context("invalid offered decision")?;
   let (kind,label)=match id {"allow_once"=>(DecisionKind::AllowOnce,"仅允许本次"),"reject_once"=>(DecisionKind::RejectOnce,"仅拒绝本次"),_=>anyhow::bail!("unsupported decision")};
   Ok(OfferedDecision{id:id.into(),kind,label:label.into()})
  }).collect::<Result<Vec<_>>>()?;
  Ok(ApprovalView{run_id:run.id.clone(),attempt:run.attempt,session:run.session.clone().context("approval session missing")?,request_id:raw["request_id"].as_str().context("request missing")?.into(),generation:raw["generation"].as_u64().context("generation missing")?,scope_hash:raw["scope_hash"].as_str().context("scope missing")?.into(),expires_at:raw["expires_at"].as_u64().context("expiry missing")?,offered,summary:raw["summary"].as_str().unwrap_or("项目审批").chars().take(1024).collect(),simulated:false,can_decide:now<run.deadline})
 }
 pub fn approvals(&mut self,now:u64)->Result<Vec<ApprovalView>>{
  if !self.host_configured(){return Ok(Vec::new())}
  self.open_engine()?;
  let engine=self.engine.as_ref().context("project host unavailable")?;
  let mut result=Vec::new();let mut seen=std::collections::BTreeSet::new();
  for project in &self.items {
   for action in &project.actions {
    let Some(run_id)=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("action:{}",action.id)],|row|row.get::<_,String>(0)).optional()? else {continue};
    let run=engine.store.run(&run_id)?;
    let Ok(actor)=self.project_run_actor(&run) else {continue};
    if !seen.insert(run.id.clone()){continue}
    for approval in engine.store.approvals(&actor,&run.id,now)? {result.push(Self::approval_view(&run,&approval,now)?);}
   }
  }
  Ok(result)
 }
 // Caller serializes project commands with the controller ServiceLock. The
 // separate workflow/host ledgers are not an atomic external-writer boundary.
 pub fn decide(&mut self,decision:&Decision,attempt:u32,session:&str,now:u64)->Result<Value>{
  self.open_engine()?;
  let run=self.engine.as_ref().context("project host unavailable")?.store.run(&decision.run_id)?;
  let actor=self.project_run_actor(&run)?;
  decide_with_binding(&mut self.engine.as_mut().context("project host unavailable")?.store,&actor,decision,Some((attempt,session)),now)
 }
 fn save(&mut self,mut p:ProjectSnapshot)->Result<Value>{project(&mut p);let body=serde_json::to_string(&p)?;self.store.db.execute("INSERT INTO projects(id,body) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET body=excluded.body",params![p.id,body])?;let value=serde_json::to_value(&p)?;if let Some(old)=self.items.iter_mut().find(|i|i.id==p.id){*old=p}else{self.items.push(p)}Ok(value)}
 pub fn command(&mut self,command:UiCommand)->Result<Value>{use UiCommand::*;
  if let ProjectCreate{name}=command{ensure!(!name.trim().is_empty()&&name.len()<=256&&self.items.len()<100,"invalid project name or project limit");let id=uuid::Uuid::new_v4().to_string();let(project_path,product_path)=self.managed_paths(&id)?;self.store.db.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",params![format!("pipeline:{}",id),json!({"version":1,"stages":DEFAULT_PIPELINE_STAGES}).to_string()])?;return self.save(ProjectSnapshot{direct:None,plan:vec![],id,name:name.trim().into(),phase:"needs_document".into(),project_path,product_path,document:None,tasks:vec![],actions:vec![],blockers:vec![],can_confirm:false,can_split:false,can_start:false,can_test:false,can_repair:false,can_accept:false,newer_document:false})}
  if let ProjectDelete{project_id,force}=command{
   let p=self.items.iter().find(|p|p.id==project_id).cloned().context("unknown project")?;
   let unresolved=busy(&p)||p.direct.as_ref().is_some_and(|d|d.active.is_some()||d.pending_save.is_some());
   ensure!(force||!unresolved,"项目仍有未结束的任务；请先暂停任务，或选择强制清空删除");
   let mut keys:Vec<String>=vec![format!("tasks:{}",p.id),format!("acceptance:{}",p.id),format!("test-spec:{}",p.id),format!("test-artifact:{}",p.id)];
   for action in &p.actions{keys.push(format!("action:{}",action.id));keys.push(format!("ingested:{}",action.id));}
   for key in &keys{self.store.db.execute("DELETE FROM project_settings WHERE key=?1",[key.as_str()])?;}
   self.store.db.execute("DELETE FROM project_documents WHERE project=?1",[p.id.as_str()])?;
   self.store.db.execute("DELETE FROM direct_packages WHERE project=?1",[p.id.as_str()])?;
   self.store.db.execute("DELETE FROM projects WHERE id=?1",[p.id.as_str()])?;
   let cleared=self.remove_managed_project_dir(&p.id)?;
   self.items.retain(|item|item.id!=p.id);
   return Ok(json!({"deleted":true,"project_id":p.id,"force":force,"cleared_paths":cleared}));
  }
  if let ProjectConfigure{config_path}=command{ensure!(self.unfinished()==0,"cannot replace host config while project execution is unresolved");let mut raw=Vec::new();std::fs::File::open(&config_path)?.take(65537).read_to_end(&mut raw)?;ensure!(raw.len()<=65536,"configuration bound");let cfg:crate::config::Config=serde_json::from_slice(&raw)?;cfg.validate()?;ensure!(cfg.mode==crate::config::Mode::Real&&cfg.role=="controller","real controller host configuration required");ensure!(cfg.ao.is_some()&&cfg.reason_endpoint.is_some()&&cfg.endpoint.is_some(),"AO, Reason and controller endpoint configuration required");cfg.load_nodes(config_path.parent().unwrap_or(Path::new(".")))?;self.store.db.execute("INSERT INTO project_settings VALUES('config',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[config_path.to_string_lossy().as_ref()])?;self.config=Some(config_path);self.engine=None;return Ok(json!({"configured":true,"external_readiness":"not_probed","model_called":false}))}
  let id=match &command{ProjectImport{project_id,..}|ProjectConfirm{project_id,..}|ProjectPlanSet{project_id,..}|ProjectSplit{project_id}|TaskReview{project_id,..}|TaskRedo{project_id,..}|ProjectStart{project_id}|ProjectTest{project_id}|ProjectRepair{project_id,..}|ProjectAccept{project_id}|ProjectRefresh{project_id}=>project_id,_=>anyhow::bail!("not a project command")};let mut p=self.items.iter().find(|p|p.id==*id).context("unknown project")?.clone();project(&mut p);
  match command {
   ProjectImport{path,..}=>{ensure!(!busy(&p)&&!p.direct.as_ref().is_some_and(|d|d.active.is_some()||d.pending_save.is_some()),"execution unresolved; cannot replace document");ensure!(path.extension().and_then(|s|s.to_str()).is_some_and(|s|s.eq_ignore_ascii_case("md")||s.eq_ignore_ascii_case("txt")),"only UTF8 md/txt allowed");let mut raw=Vec::new();std::fs::File::open(&path)?.take(256*1024+1).read_to_end(&mut raw)?;ensure!(raw.len()<=256*1024&&!raw.is_empty(),"document must contain 1..256KiB bytes");let sha256=hex::encode(Sha256::digest(&raw));let text=String::from_utf8(raw).context("strict UTF8 required")?;ensure!(!text.trim().is_empty(),"empty document");let version=p.document.as_ref().map_or(Ok(1),|d|d.version.checked_add(1).context("version overflow"))?;let d=DocumentSnapshot{version,filename:path.file_name().context("filename missing")?.to_string_lossy().into(),sha256,text,confirmed:false};let plan=super::direct_work::propose_plan(&d.text);self.store.db.execute("INSERT INTO project_documents VALUES(?1,?2,?3)",params![p.id,version,serde_json::to_string(&d)?])?;p.document=Some(d);p.plan=plan;p.direct=if p.direct.as_ref().is_some_and(|d|d.unfinished_submission()){p.direct}else{None};p.tasks.clear();p.phase="document_review".into();p.blockers.clear();},
   ProjectConfirm{version,sha256,..}=>{ensure!(p.can_confirm,"document cannot be confirmed now");let d=p.document.as_mut().context("document required")?;ensure!(d.version==version&&d.sha256==sha256,"stale document version/hash");d.confirmed=true;if p.plan.is_empty(){p.plan=super::direct_work::propose_plan(&d.text);}p.phase="confirmed".into();self.store.db.execute("UPDATE project_documents SET body=?1 WHERE project=?2 AND version=?3",params![serde_json::to_string(d)?,p.id,version])?;},
   TaskReview{task_id,approve,reason,..}=>{ensure!(matches!(p.phase.as_str(),"task_review"|"ready")&&p.actions.iter().filter(|a|matches!(a.state.as_str(),"requested"|"running"|"unknown"|"report_pending_exit")).all(|a|a.kind=="split"&&a.state=="report_pending_exit"),"task review not available");let t=p.tasks.iter_mut().find(|t|t.id==task_id).context("unknown task")?;ensure!(approve||!reason.trim().is_empty(),"rejection reason required");ensure!(reason.len()<=4096,"reason bound");t.review=if approve{"approved"}else{"rejected"}.into();t.reason=if approve{None}else{Some(reason)};p.phase=if p.tasks.iter().all(|t|t.review=="approved"){"ready"}else{"task_review"}.into();},
   ProjectAccept{..}=>{ensure!(p.can_accept,"independent tests must pass before manual acceptance");ensure!(!p.actions.iter().any(|a|a.kind=="accept"),"project acceptance already recorded");let test=p.actions.iter().rev().find(|a|a.kind=="test"&&a.state=="succeeded").context("successful test action required")?;let d=p.document.as_ref().context("document absent")?;let spec_key=format!("test-spec:{}",p.id);let artifact_key=format!("test-artifact:{}",p.id);let spec_raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[&spec_key],|r|r.get(0)).context("frozen test specification missing")?;let artifact_raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[&artifact_key],|r|r.get(0)).context("frozen test artifact missing")?;let spec:Value=serde_json::from_str(&spec_raw)?;let artifact:Value=serde_json::from_str(&artifact_raw)?;let evidence=json!({"schema":"project-acceptance/1","project_id":p.id,"document_version":d.version,"document_sha256":d.sha256,"test_action_id":test.id,"test_spec_sha256":spec["input"]["sha256"],"artifact_sha256":artifact["input"]["sha256"],"accepted":true});self.store.db.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",params![format!("acceptance:{}",p.id),evidence.to_string()])?;p.actions.push(ProjectActionSnapshot{id:uuid::Uuid::new_v4().to_string(),kind:"accept".into(),state:"succeeded".into(),session:None,detail:"人工验收证据已持久化；项目已接受".into()});p.phase="accepted".into();},
   ProjectRefresh{..}=>{let(root,product)=self.managed_paths(&p.id)?;p.project_path=root;p.product_path=product;},
   // §6.1: the file plan is shown and editable on the project page before the
   // first step is dispatched. Once a step has started the plan is frozen.
   ProjectPlanSet{paths,..}=>{
    ensure!(p.document.as_ref().is_some_and(|d|d.confirmed),"请先确认文档版本，再编辑文件清单");
    ensure!(!busy(&p),"项目执行尚未结束，不能修改文件清单");
    ensure!(p.direct.as_ref().is_none_or(|d|d.completed.is_empty()&&d.active.is_none()&&d.pending_save.is_none()&&d.failed.is_none()),"已开始执行或已有失败记录的步骤不能改用新的文件清单");
    ensure!((1..=super::direct_work::MAX_STEPS).contains(&paths.len()),"文件清单需要 1–{} 个文件",super::direct_work::MAX_STEPS);
    let mut plan=Vec::with_capacity(paths.len());let mut seen=std::collections::BTreeSet::new();
    for (index,path) in paths.iter().enumerate(){
     let path=path.trim();super::direct_work::validate_plan_path(path)?;
     ensure!(seen.insert(path.to_ascii_lowercase()),"文件清单路径重复：{path}");
     let responsibility=p.plan.get(index).map(|step|step.responsibility.clone()).unwrap_or_default();
     plan.push(super::direct_work::PlanStep{path:path.into(),responsibility});
    }
    p.plan=plan;p.blockers.clear();
   },
   action=>{let repair_reason=match &action{ProjectRepair{reason,..}=>Some(reason.trim().to_owned()),_=>None};let redo_target=match &action{TaskRedo{task_id,..}=>Some(task_id.clone()),_=>None};let kind=match action{ProjectSplit{..}=>{ensure!(p.can_split,"confirm uploaded document before split");"split"},TaskRedo{ref task_id,..}=>{ensure!(!busy(&p)&&p.tasks.iter().any(|t|t.id==*task_id&&t.review=="rejected"&&t.reason.is_some()),"rejected task and reason required");"redo"},ProjectStart{..}=>{ensure!(p.can_start,"all real split tasks require approval and manual start");"develop"},ProjectTest{..}=>{ensure!(p.can_test,"development has not completed");"test"},ProjectRepair{ref reason,..}=>{ensure!(p.can_repair&&!reason.trim().is_empty(),"explicit repair reason after failed test required");"repair"},_=>anyhow::bail!("unsupported project action")};if kind=="split"&&self.config.is_some(){let path=self.config.clone().context("host config missing")?;if self.engine.is_none(){self.engine=Some(ProjectEngine::open(&path)?);}let action_id=uuid::Uuid::new_v4().to_string();let d=p.document.as_ref().context("confirmed document required")?;let work=super::project_work::ProjectWork{schema:"project-work/1".into(),project_id:p.id.clone(),action_id:action_id.clone(),stage:super::project_work::ProjectStage::Split,document:super::project_work::ConfirmedDocument{version:d.version,sha256:d.sha256.clone(),text:d.text.clone()},tasks:vec![],target_task:None,repair_reason:None,repair_round:0,test_spec:None,artifact:None,target_path:None,target_bytes:None,completed_files:vec![]};let run=self.dispatch_with_bound_skills(&crate::config::Actor::Local(p.id.clone()),&work,timestamp())?;self.store.db.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2)",params![format!("action:{}",action_id),run.id])?;p.actions.push(ProjectActionSnapshot{id:action_id,kind:kind.into(),state:"requested".into(),session:None,detail:"已持久派工；等待签名Runner/AO项目就绪，不代表模型已执行".into()});p.phase="splitting".into();p.blockers.clear();return self.save(p)}if kind=="redo"&&self.config.is_some(){let path=self.config.clone().context("host config missing")?;if self.engine.is_none(){self.engine=Some(ProjectEngine::open(&path)?);}let action_id=uuid::Uuid::new_v4().to_string();let d=p.document.as_ref().context("confirmed document required")?;let target=redo_target.context("redo target required")?;ensure!(matches!(p.phase.as_str(),"task_review"|"ready")&&!p.tasks.is_empty(),"redo requires reviewed tasks");let rejected=p.tasks.iter().find(|task|task.id==target).context("unknown redo task")?;ensure!(rejected.review=="rejected"&&rejected.reason.as_ref().is_some_and(|reason|!reason.trim().is_empty()),"rejected task and reason required");let raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("tasks:{}",p.id)],|r|r.get(0)).context("split task input missing")?;let inputs:Value=serde_json::from_str(&raw)?;let source_for=|id:&str|->Result<&Value>{inputs.as_array().and_then(|items|items.iter().find(|item|item["id"]==id)).context("split task identity missing")};let mut closure=std::collections::BTreeSet::from([target.clone()]);loop{let mut changed=false;for task in &p.tasks{let source=source_for(&task.id)?;let depends=source["depends_on"].as_array().cloned().unwrap_or_default();if depends.iter().any(|dependency|dependency.as_str().is_some_and(|id|closure.contains(id)))&&closure.insert(task.id.clone()){changed=true;}}if !changed{break;}}let tasks=p.tasks.iter().filter(|task|closure.contains(&task.id)).map(|task|{let source=source_for(&task.id)?;let review=if task.id==target{"rejected".into()}else{"pending".into()};Ok(super::project_work::WorkTask{id:task.id.clone(),title:task.title.clone(),description:task.description.clone(),acceptance:task.acceptance.clone(),depends_on:serde_json::from_value(source["depends_on"].clone()).unwrap_or_default(),review,reason:if task.id==target{task.reason.clone()}else{None}})}).collect::<Result<Vec<_>>>()?;let work=super::project_work::ProjectWork{schema:"project-work/1".into(),project_id:p.id.clone(),action_id:action_id.clone(),stage:super::project_work::ProjectStage::Redo,document:super::project_work::ConfirmedDocument{version:d.version,sha256:d.sha256.clone(),text:d.text.clone()},tasks,target_task:Some(target.clone()),repair_reason:None,repair_round:0,test_spec:None,artifact:None,target_path:None,target_bytes:None,completed_files:vec![]};let run=self.dispatch_with_bound_skills(&crate::config::Actor::Local(p.id.clone()),&work,timestamp())?;self.store.db.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2)",params![format!("action:{}",action_id),run.id])?;for task in &mut p.tasks{if closure.contains(&task.id){task.review="pending".into();if task.id!=target{task.reason=None;}}}p.actions.push(ProjectActionSnapshot{id:action_id,kind:kind.into(),state:"requested".into(),session:None,detail:"已持久派发目标任务及传递下游重做；等待独立执行，不代表自动开工或模型已执行".into()});p.phase="redoing".into();p.blockers.clear();return self.save(p)}if kind=="repair"&&self.config.is_some(){let path=self.config.clone().context("host config missing")?;if self.engine.is_none(){self.engine=Some(ProjectEngine::open(&path)?);}let action_id=uuid::Uuid::new_v4().to_string();let d=p.document.as_ref().context("confirmed document required")?;ensure!(p.phase=="test_failed"&&!p.tasks.is_empty(),"failed test with approved tasks required");let round=p.actions.iter().filter(|a|a.kind=="repair").count() as u32+1;ensure!(round<=2,"repair round limit reached");let load=|key:String|->Result<super::project_work::FrozenInput>{let raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[key],|r|r.get(0)).context("frozen project input missing")?;let value:Value=serde_json::from_str(&raw)?;ensure!(value["document_version"]==d.version&&value["document_sha256"]==d.sha256,"frozen project input document identity mismatch");let input:super::project_work::FrozenInput=serde_json::from_value(value["input"].clone())?;ensure!(input.sha256==hex::encode(Sha256::digest(input.text.as_bytes())),"frozen project input hash mismatch");Ok(input)};let spec=load(format!("test-spec:{}",p.id))?;let artifact=load(format!("test-artifact:{}",p.id))?;let raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("tasks:{}",p.id)],|r|r.get(0)).context("split task input missing")?;let inputs:Value=serde_json::from_str(&raw)?;let tasks=p.tasks.iter().map(|t|{let source=inputs.as_array().and_then(|items|items.iter().find(|item|item["id"]==t.id)).context("split task identity missing")?;Ok(super::project_work::WorkTask{id:t.id.clone(),title:t.title.clone(),description:t.description.clone(),acceptance:t.acceptance.clone(),depends_on:serde_json::from_value(source.get("depends_on").cloned().unwrap_or_else(||json!([])))?,review:t.review.clone(),reason:t.reason.clone()})}).collect::<Result<Vec<_>>>()?;let work=super::project_work::ProjectWork{schema:"project-work/1".into(),project_id:p.id.clone(),action_id:action_id.clone(),stage:super::project_work::ProjectStage::Repair,document:super::project_work::ConfirmedDocument{version:d.version,sha256:d.sha256.clone(),text:d.text.clone()},tasks,target_task:None,repair_reason:repair_reason,repair_round:round,test_spec:Some(spec),artifact:Some(artifact),target_path:None,target_bytes:None,completed_files:vec![]};let run=self.dispatch_with_bound_skills(&crate::config::Actor::Local(p.id.clone()),&work,timestamp())?;self.store.db.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2)",params![format!("action:{}",action_id),run.id])?;p.actions.push(ProjectActionSnapshot{id:action_id,kind:kind.into(),state:"requested".into(),session:None,detail:"已持久派工返修；复用冻结测试规范，等待签名Runner/AO项目就绪，不代表模型已执行".into()});p.phase="repairing".into();p.blockers.clear();return self.save(p)}if kind=="test"&&self.config.is_some(){let path=self.config.clone().context("host config missing")?;if self.engine.is_none(){self.engine=Some(ProjectEngine::open(&path)?);}let action_id=uuid::Uuid::new_v4().to_string();let d=p.document.as_ref().context("confirmed document required")?;ensure!(p.phase=="developed"&&!p.tasks.is_empty(),"developed project with approved tasks required");let load=|key:String|->Result<Option<super::project_work::FrozenInput>>{let raw:Option<String>=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[key],|r|r.get(0)).optional()?;raw.map(|raw|{let value:Value=serde_json::from_str(&raw)?;ensure!(value["document_version"]==d.version&&value["document_sha256"]==d.sha256,"frozen project input document identity mismatch");let input:super::project_work::FrozenInput=serde_json::from_value(value["input"].clone())?;ensure!(input.sha256==hex::encode(Sha256::digest(input.text.as_bytes())),"frozen project input hash mismatch");Ok(input)}).transpose()};let spec=load(format!("test-spec:{}",p.id))?.unwrap_or(frozen_spec(&p)?);let artifact=load(format!("test-artifact:{}",p.id))?.unwrap_or(frozen_artifact(&p,&self.state)?);let tx=self.store.db.transaction_with_behavior(TransactionBehavior::Immediate)?;for(key,input)in [(format!("test-spec:{}",p.id),&spec),(format!("test-artifact:{}",p.id),&artifact)]{let value=json!({"document_version":d.version,"document_sha256":d.sha256,"input":input});tx.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO NOTHING",params![key,value.to_string()])?;}tx.commit()?;let raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("tasks:{}",p.id)],|r|r.get(0)).context("split task input missing")?;let inputs:Value=serde_json::from_str(&raw)?;let tasks=p.tasks.iter().map(|t|{let source=inputs.as_array().and_then(|items|items.iter().find(|item|item["id"]==t.id)).context("split task identity missing")?;Ok(super::project_work::WorkTask{id:t.id.clone(),title:t.title.clone(),description:t.description.clone(),acceptance:t.acceptance.clone(),depends_on:serde_json::from_value(source.get("depends_on").cloned().unwrap_or_else(||json!([])))?,review:t.review.clone(),reason:t.reason.clone()})}).collect::<Result<Vec<_>>>()?;let work=super::project_work::ProjectWork{schema:"project-work/1".into(),project_id:p.id.clone(),action_id:action_id.clone(),stage:super::project_work::ProjectStage::Test,document:super::project_work::ConfirmedDocument{version:d.version,sha256:d.sha256.clone(),text:d.text.clone()},tasks,target_task:None,repair_reason:None,repair_round:0,test_spec:Some(spec),artifact:Some(artifact),target_path:None,target_bytes:None,completed_files:vec![]};let run=self.dispatch_with_bound_skills(&crate::config::Actor::Local(p.id.clone()),&work,timestamp())?;self.store.db.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2)",params![format!("action:{}",action_id),run.id])?;p.actions.push(ProjectActionSnapshot{id:action_id,kind:kind.into(),state:"requested".into(),session:None,detail:"已持久化独立测试规范和产物身份；等待签名Runner/AO项目就绪，不代表模型已执行".into()});p.phase="testing".into();p.blockers.clear();return self.save(p)}if kind=="develop"&&self.config.is_some(){let path=self.config.clone().context("host config missing")?;if self.engine.is_none(){self.engine=Some(ProjectEngine::open(&path)?);}let action_id=uuid::Uuid::new_v4().to_string();let d=p.document.as_ref().context("confirmed document required")?;let raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("tasks:{}",p.id)],|r|r.get(0)).context("split task input missing")?;let inputs:Value=serde_json::from_str(&raw)?;let tasks=p.tasks.iter().map(|t|{let source=inputs.as_array().and_then(|items|items.iter().find(|item|item["id"]==t.id)).context("split task identity missing")?;Ok(super::project_work::WorkTask{id:t.id.clone(),title:t.title.clone(),description:t.description.clone(),acceptance:t.acceptance.clone(),depends_on:serde_json::from_value(source.get("depends_on").cloned().unwrap_or_else(||json!([])))?,review:t.review.clone(),reason:t.reason.clone()})}).collect::<Result<Vec<_>>>()?;let work=super::project_work::ProjectWork{schema:"project-work/1".into(),project_id:p.id.clone(),action_id:action_id.clone(),stage:super::project_work::ProjectStage::Develop,document:super::project_work::ConfirmedDocument{version:d.version,sha256:d.sha256.clone(),text:d.text.clone()},tasks,target_task:None,repair_reason:None,repair_round:0,test_spec:None,artifact:None,target_path:None,target_bytes:None,completed_files:vec![]};let run=self.dispatch_with_bound_skills(&crate::config::Actor::Local(p.id.clone()),&work,timestamp())?;self.store.db.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2)",params![format!("action:{}",action_id),run.id])?;p.actions.push(ProjectActionSnapshot{id:action_id,kind:kind.into(),state:"requested".into(),session:None,detail:"已持久派工；等待签名Runner/AO项目就绪，不代表模型已执行".into()});p.phase="developing".into();p.blockers.clear();return self.save(p)}let message=if self.config.is_none(){"这一步需要连接真实执行主机才能继续。
【现在的情况】你还没在“执行依赖配置”里加载主机配置文件，所以拆分/开发/测试都不会真正跑起来。
【怎么办】1) 准备好执行主机的配置文件（JSON）；2) 展开上方“执行依赖配置”，填入路径并点“加载执行配置”；3) 回到这里重新点击本按钮。导入文档、确认版本不受影响，随时可以做。"}else{"主机配置已加载，但文档任务的执行链路（Runner 就绪与报告接线）尚未打通。
【现在的情况】配置文件本身没问题，但系统还不能把任务真正发出去执行。
【怎么办】这是当前版本的能力边界，不是你的操作问题。项目数据已安全保存，请保留项目等待后续版本；无需重试或重新配置。"};p.blockers=vec![message.into()];p.actions.push(ProjectActionSnapshot{id:uuid::Uuid::new_v4().to_string(),kind:kind.into(),state:"blocked".into(),session:None,detail:message.into()});self.save(p)?;anyhow::bail!("{message}")}
  }self.save(p)
 }
 pub fn tick(&mut self)->Result<()> {
  if self.engine.is_none(){let path=self.config.as_ref().context("host config unavailable")?;self.engine=Some(ProjectEngine::open(path)?);}
  let mut engine=self.engine.take().context("project engine unavailable")?;
  let transport=engine.tick();
  let result=(||->Result<()> {
   for mut p in self.items.clone(){
    let artifact_project=p.clone();
    let mut changed=false;let mut settings:Vec<(String,String)>=vec![];
    for a in &mut p.actions {
     if !matches!(a.state.as_str(),"requested"|"running"|"unknown"|"report_pending_exit"){continue}
     let run_id:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("action:{}",a.id)],|r|r.get(0))?;
     let run=engine.store.run(&run_id)?;a.session=run.session.clone();
     // `abandoned` is a terminal a human chose without exit proof. It closes the
     // action (no longer busy) and is surfaced as such; it is not a completion.
     if run.status=="abandoned" {
      let reason=run.detail.pointer("/abandon/reason").and_then(|v|v.as_str()).unwrap_or("已放弃");
      a.state="abandoned".into();
      a.detail=format!("已放弃：{reason}");
      let blocker=format!("{} 已放弃：{reason}",a.kind);
      if !p.blockers.iter().any(|b|b==&blocker){p.blockers.push(blocker);}
      changed=true;
      continue;
     }
     a.state=if run.status=="unknown"{"unknown"}else{"running"}.into();a.detail=format!("Controller run {}: {}",run.id,run.status);
     // A report may be shown (e.g. split tasks a human must review) before the
     // run's exit is independently admitted, but it must never be projected as a
     // completed action or materialized as an artifact until the run is `done`
     // AND owner-admitted (H11). Every branch below therefore treats a
     // non-admitted run exactly like an unreleased one.
     let admitted = run.status=="done" && run.detail.get("owner_admission")==Some(&json!("admitted"));
     if let Some(result)=run.detail.get("report").and_then(|r|r.get("project_result")) {
      let d=p.document.as_ref().context("document absent")?;
      ensure!(result["project_id"]==p.id&&result["action_id"]==a.id&&result["document_version"]==d.version&&result["document_sha256"]==d.sha256,"project stage report scope mismatch");
      if a.kind=="develop" {
       let package=run.detail.get("report").and_then(|r|r.get("artifact")).context("verified develop artifact package missing")?;
       let released=admitted&&engine.store.assignment(&run.id,run.attempt)?.is_some_and(|assignment|assignment.released);
       if released { materialize_artifact(&self.state,&artifact_project,a,package)?; a.state="succeeded".into(); a.detail="真实产物包已验证、写入托管产品目录且执行退出已独立证明".into(); p.phase="developed".into(); p.blockers.clear(); } else { a.state="report_pending_exit".into(); a.detail="真实产物包已读取；执行退出未获独立证明，保留名额，禁止投影完成".into(); p.blockers=vec![a.detail.clone()]; }
      } else if a.kind=="repair" {
       let package=run.detail.get("report").and_then(|r|r.get("artifact")).context("verified repair artifact package missing")?;
       let released=admitted&&engine.store.assignment(&run.id,run.attempt)?.is_some_and(|assignment| assignment.released);
       if released { materialize_artifact(&self.state,&artifact_project,a,package)?; let fresh_artifact=frozen_artifact(&artifact_project,&self.state)?; let document=artifact_project.document.as_ref().context("document absent")?; settings.push((format!("test-artifact:{}",p.id),json!({"document_version":document.version,"document_sha256":document.sha256,"input":fresh_artifact}).to_string())); a.state="succeeded".into(); a.detail="返修产物包已验证、写入托管产品目录且执行退出已独立证明；等待显式复测".into(); p.phase="developed".into(); p.blockers.clear(); } else { a.state="report_pending_exit".into(); a.detail="返修产物包已读取；执行退出未获独立证明，保留名额，禁止投影完成".into(); p.blockers=vec![a.detail.clone()]; }
      } else if a.kind=="redo" {
       let work=run.detail.get("project_work").context("redo project work missing")?;
       ensure!(result["stage"]=="redo"&&work["stage"]=="redo","redo stage mismatch");
       let target=work["target_task"].as_str().context("redo target missing")?;
       let expected=work["tasks"].as_array().context("redo task closure missing")?;
       let expected_ids:std::collections::BTreeSet<String>=expected.iter().map(|task|task["id"].as_str().map(str::to_owned).context("redo task id missing")).collect::<Result<_>>()?;
       ensure!(!expected_ids.is_empty()&&expected_ids.contains(target),"redo task closure invalid");
       let reported=result["tasks"].as_array().context("redo tasks missing")?;
       let mut reported_ids=std::collections::BTreeSet::new();
       for task in reported {let id=task["id"].as_str().context("redo result task id missing")?;ensure!(expected_ids.contains(id)&&reported_ids.insert(id.to_owned()),"redo result escaped target closure or duplicated task");let depends=task["depends_on"].as_array().context("redo result dependencies missing")?;ensure!(depends.iter().all(|dependency|dependency.as_str().is_some_and(|dependency|dependency!=id&&expected_ids.contains(dependency))),"redo result dependency escaped closure or self-dependency");}
       ensure!(reported_ids==expected_ids,"redo result must cover exact target dependency closure");
       let released=admitted&&engine.store.assignment(&run.id,run.attempt)?.is_some_and(|assignment|assignment.released);
       if released {let raw:String=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("tasks:{}",p.id)],|r|r.get(0)).context("split task input missing")?;let mut inputs:Value=serde_json::from_str(&raw)?;for reported_task in reported{let id=reported_task["id"].as_str().context("redo result task id missing")?;let title=reported_task["title"].as_str().context("redo result task title missing")?;let description=reported_task["description"].as_str().context("redo result task description missing")?;let acceptance=reported_task["acceptance"].as_str().context("redo result task acceptance missing")?;let input=inputs.as_array_mut().context("split task inputs must be an array")?.iter_mut().find(|input|input["id"]==id).context("redo task input missing")?;input["title"]=json!(title);input["description"]=json!(description);input["acceptance"]=json!(acceptance);input["depends_on"]=reported_task["depends_on"].clone();let task=p.tasks.iter_mut().find(|task|task.id==id).context("redo task snapshot missing")?;task.title=title.into();task.description=description.into();task.acceptance=acceptance.into();task.review="pending".into();if id!=target{task.reason=None;}}settings.push((format!("tasks:{}",p.id),serde_json::to_string(&inputs)?));a.state="succeeded".into();a.detail="重做结果与目标依赖闭包已验证且执行退出已独立证明；新任务内容已持久化，等待逐项复审".into();p.phase="task_review".into();p.blockers.clear();} else {a.state="report_pending_exit".into();a.detail="重做结果已读取；执行退出未获独立证明，保留名额，禁止投影复审完成".into();p.blockers=vec![a.detail.clone()];}
      } else if a.kind=="test" {
       let work=run.detail.get("project_work").context("test project work missing")?;
       let spec_hash=result["test_spec_sha256"].as_str().context("test specification identity missing")?;
       let artifact_hash=result["artifact_sha256"].as_str().context("test artifact identity missing")?;
       ensure!(spec_hash==work["test_spec"]["sha256"]&&artifact_hash==work["artifact"]["sha256"],"test result input identity mismatch");
       let passed=result["passed"].as_bool().context("test result outcome missing")?;
       let released=admitted&&engine.store.assignment(&run.id,run.attempt)?.is_some_and(|assignment|assignment.released);
       if released { a.state="succeeded".into(); a.detail=if passed{"独立测试报告与退出证据均已验证；等待人工验收".into()}else{"独立测试失败与退出证据均已验证；等待显式返修".into()}; p.phase=if passed{"awaiting_acceptance"}else{"test_failed"}.into(); p.blockers.clear(); } else { a.state="report_pending_exit".into(); a.detail="独立测试报告已读取；执行退出未获独立证明，保留名额，禁止投影结论".into(); p.blockers=vec![a.detail.clone()]; }
      } else if a.kind=="split" {
       let key=format!("ingested:{}",a.id);let digest=hex::encode(Sha256::digest(serde_json::to_vec(result)?));
       let prior:Option<String>=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[&key],|r|r.get(0)).optional()?;
       if let Some(prior)=prior {ensure!(prior==digest,"split result changed after user review; retained previous task decisions");}
       else {
        let tasks=result["tasks"].as_array().context("split tasks missing")?;
        p.tasks=tasks.iter().map(|t|Ok(TaskSnapshot{id:t["id"].as_str().context("task id absent")?.into(),title:t["title"].as_str().context("task title absent")?.into(),description:t["description"].as_str().context("task description absent")?.into(),acceptance:t["acceptance"].as_str().context("task acceptance absent")?.into(),review:"pending".into(),reason:None})).collect::<Result<_>>()?;
        settings.push((format!("tasks:{}",p.id),serde_json::to_string(tasks)?));settings.push((key,digest));p.phase="task_review".into();
       }
       let released=admitted&&engine.store.assignment(&run.id,run.attempt)?.is_some_and(|a|a.released);
       a.state=if released{"succeeded"}else{"report_pending_exit"}.into();a.detail=if released{"真实拆分结果已验证且执行退出"}else{"真实拆分结果已读取；执行退出未获独立证明，保留名额，禁止后续开工"}.into();p.blockers=if released{vec![]}else{vec![a.detail.clone()]};
      }
     }
     changed=true;
    }
    if changed {
     project(&mut p);
     // Result identity, dependency input and initial task reviews commit together.
     let tx=self.store.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
     for(key,value)in settings{tx.execute("INSERT INTO project_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![key,value])?;}
     tx.execute("UPDATE projects SET body=?1 WHERE id=?2",params![serde_json::to_string(&p)?,p.id])?;tx.commit()?;
     if let Some(old)=self.items.iter_mut().find(|old|old.id==p.id){*old=p;}
    }
   }Ok(())
  })();self.engine=Some(engine);result?;
  for item in &mut self.items {
   if transport.is_err(){
    if !item.blockers.iter().any(|blocker|blocker==TRANSPORT_BLOCKER){item.blockers.push(TRANSPORT_BLOCKER.into());}
   }else{item.blockers.retain(|blocker|blocker!=TRANSPORT_BLOCKER);}
   project(item);
  }
  // Opt-in automatic four-role handoff: only the non-gated transitions are
  // auto-issued — a `ready` project (all tasks individually approved) starts
  // development on the develop role; a `developed` project runs independent
  // tests on the test role. Task review, manual repair, and final acceptance
  // stay human. The same `command()` the UI calls is used, so all role pinning
  // and frozen-input logic is identical. A failed auto-issue is surfaced as the
  // command's own error and never silently retried in the same tick.
  if transport.is_ok() && self.engine.as_ref().is_some_and(|e| e.auto_handoff) {
   let mut commands=Vec::new();
   let mut unsupported=Vec::new();
   for p in self.items.iter() {
    let raw:Option<String>=self.store.db.query_row("SELECT value FROM project_settings WHERE key=?1",[format!("pipeline:{}",p.id)],|r|r.get(0)).optional().unwrap_or(None);
    let value=raw.as_deref().and_then(|raw|serde_json::from_str::<serde_json::Value>(raw).ok());
    let stages=parse_pipeline_template(value.as_ref());
    if stages.is_empty() {
     if !busy(p)&&p.phase!="accepted" { unsupported.push(p.id.clone()); }
    } else if !busy(p) {
     commands.extend(auto_advance_commands(std::slice::from_ref(p),&stages));
    }
   }
   for id in unsupported {
    if let Some(pos)=self.items.iter().position(|p|p.id==id) {
     let message="流水线模板版本不受支持；自动推进已停用";
     let mut p=self.items[pos].clone();
     if !p.blockers.iter().any(|b|b.contains(message)) {
      p.blockers.insert(0,message.to_string());
      let _=self.save(p);
     }
    }
   }
   for cmd in commands { let _=self.command(cmd); }
  }
  transport
 }
 pub fn unfinished(&self)->usize{self.items.iter().flat_map(|p|&p.actions).filter(|a|matches!(a.state.as_str(),"requested"|"running"|"unknown"|"report_pending_exit")).count()}
}
pub fn is_project_command(c:&UiCommand)->bool{use UiCommand::*;matches!(c,ProjectCreate{..}|ProjectImport{..}|ProjectConfirm{..}|ProjectPlanSet{..}|ProjectSplit{..}|TaskReview{..}|TaskRedo{..}|ProjectStart{..}|ProjectTest{..}|ProjectRepair{..}|ProjectAccept{..}|ProjectRefresh{..}|ProjectDelete{..}|ProjectConfigure{..})}

/// The fixed seven-stage pipeline vocabulary. Every project stores a template
/// (`project_settings` key `pipeline:<project_id>`) whose `stages` select which
/// of these run automatically; the human gates (`human_task_review`,
/// `artifact_review`, `evidence_review`, `human_accept`) are names in the
/// vocabulary but never issue commands — they exist so a template can document
/// where the human sits, and so stage order stays explicit.
pub const DEFAULT_PIPELINE_STAGES:[&str;7]=["split","human_task_review","develop","test","artifact_review","evidence_review","human_accept"];
fn default_pipeline_stages()->Vec<&'static str>{DEFAULT_PIPELINE_STAGES.to_vec()}

/// Parse a stored pipeline template into its stage list.
///   - absent row / non-object value / missing version / missing-or-bad stages /
///     any unknown stage → the full default template (fail-open to the same
///     behavior as projects created before templates existed);
///   - a version other than 1 → an empty list: the caller issues no auto
///     commands at all (fail-closed — a newer writer's template must not drive
///     this older build), and surfaces a blocker.
pub fn parse_pipeline_template(value:Option<&serde_json::Value>)->Vec<&'static str>{
 let Some(value)=value else{return default_pipeline_stages();};
 if !value.is_object(){return default_pipeline_stages();}
 match value.get("version").and_then(|v|v.as_i64()){
  None=>return default_pipeline_stages(),
  Some(1)=>{},
  Some(_)=>return Vec::new(),
 }
 let Some(stages)=value.get("stages").and_then(|s|s.as_array()) else{return default_pipeline_stages();};
 if stages.is_empty()||stages.iter().any(|s|!s.as_str().is_some_and(|s|DEFAULT_PIPELINE_STAGES.contains(&s))){return default_pipeline_stages();}
 let mut out=Vec::new();
 for stage in stages.iter().filter_map(|s|s.as_str()){
  if let Some(known)=DEFAULT_PIPELINE_STAGES.iter().find(|known|**known==stage){out.push(*known);}
 }
 out
}

/// The template-driven automatic stage commands for the current project set.
/// Pure (no I/O) so it is unit-testable without a live transport. For each idle
/// project, exactly one mapping exists per phase:
///   - `confirmed` + template stage `split`  → ProjectSplit;
///   - `ready`     + template stage `develop` → ProjectStart;
///   - `developed` + template stage `test`    → ProjectTest.
/// A stage absent from the template is skipped for every project; the human
/// stages never issue commands; phase advancement itself still happens only
/// through `ProjectEngine::tick`'s admitted+released projection — this decides
/// who asks, not what completes.
pub fn auto_advance_commands(items:&[ProjectSnapshot],stages:&[&str])->Vec<UiCommand>{
 let mut out=Vec::new();
 for p in items.iter().filter(|p|!busy(p)) {
  match p.phase.as_str() {
   "confirmed" if stages.contains(&"split")=>{ out.push(UiCommand::ProjectSplit{project_id:p.id.clone()}); }
   "ready" if stages.contains(&"develop")=>{ out.push(UiCommand::ProjectStart{project_id:p.id.clone()}); }
   "developed" if stages.contains(&"test")=>{ out.push(UiCommand::ProjectTest{project_id:p.id.clone()}); }
   _=>{}
  }
 }
 out
}

#[cfg(test)]
mod readiness_tests {
    use super::*;
    use crate::{config::{NodeSpec, ServiceLock}, core::protocol::{Envelope, PROTOCOL}};

    #[test]
    fn failed_reason_inbox_does_not_assign_queued_work() {
        let temp = tempfile::tempdir().unwrap();
        let node = NodeSpec {
            id: "B".into(), address: "owned-B/runner".into(), key_hex: "07".repeat(32),
            slots: 1, admitted: true, healthy: false, draining: false,
            templates: vec!["sum-v1".into()],
        };
        let missing = if cfg!(windows) {
            format!(r"\\.\pipe\missing-ordering-{}", uuid::Uuid::new_v4())
        } else {
            temp.path().join("missing-reason.sock").display().to_string()
        };
        let mut engine = ProjectEngine {
            store: Store::open(&temp.path().join("controller.sqlite"), "ordering-test", &[node]).unwrap(),
            reason: crate::adapters::reason::Reason::new(missing).unwrap(),
            endpoint: "owned-A/controller".into(),
            roles: Vec::new(),
            _lock: ServiceLock::acquire(temp.path(), "controller").unwrap(),
            auto_handoff: false,
        };
        let now = timestamp();
        engine.store.probe_nodes(now).unwrap();
        let (_, probe) = engine.store.pending_outbox(10).unwrap().into_iter()
            .find(|(_, message)| message.kind == "probe").unwrap();
        let mut ready = Envelope {
            schema: PROTOCOL.into(), message_id: uuid::Uuid::new_v4().to_string(),
            deployment: probe.deployment.clone(), from: "B".into(), to: "A".into(),
            run_id: probe.run_id.clone(), attempt: probe.attempt, epoch: probe.epoch.clone(),
            kind: "ready".into(), sent_at: now, expires_at: now + 60,
            payload: json!({"address":"owned-B/runner","templates":["sum-v1"],"ao_project_ready":true}),
            mac: String::new(),
        };
        ready.sign(&hex::decode("07".repeat(32)).unwrap()).unwrap();
        engine.store.receive(&ready, now).unwrap();
        assert!(engine.store.readiness(now).unwrap()[0].healthy);
        let run = engine.store.dispatch(&Actor::Local("queued-owner".into()), "sum-v1", now).unwrap();
        let error = engine.tick().expect_err("missing Reason transport must be observable");
        assert!(error.to_string().contains("project transport unavailable"));
        let assignment = engine.store.assignment(&run.id, run.attempt).unwrap();
        assert!(assignment.is_none(), "failed inbox must invalidate readiness before assignment: {assignment:?}");
        assert_eq!(engine.store.run(&run.id).unwrap().status, "queued");
        assert!(!engine.store.readiness(now).unwrap()[0].healthy);
    }

    fn snapshot(id: &str, phase: &str, action_state: &str) -> ProjectSnapshot {
        serde_json::from_value(json!({
            "id": id, "name": "p", "phase": phase,
            "project_path": "", "product_path": "",
            "document": null, "tasks": [],
            "actions": if action_state.is_empty() { json!([]) } else { json!([{
                "id": "a1", "kind": "develop", "state": action_state, "session": null, "detail": ""
            }]) },
            "blockers": [],
            "can_confirm": false, "can_split": false, "can_start": false,
            "can_test": false, "can_repair": false, "can_accept": false
        })).unwrap()
    }

    #[test]
    fn auto_advance_issues_start_for_ready_and_test_for_developed() {
        let items = vec![
            snapshot("ready-1", "ready", ""),
            snapshot("dev-1", "developed", ""),
        ];
        let cmds = auto_advance_commands(&items, &DEFAULT_PIPELINE_STAGES);
        assert_eq!(cmds.len(), 2);
        assert!(cmds.iter().any(|c| matches!(c, UiCommand::ProjectStart { project_id } if project_id == "ready-1")));
        assert!(cmds.iter().any(|c| matches!(c, UiCommand::ProjectTest { project_id } if project_id == "dev-1")));
    }

    #[test]
    fn auto_advance_never_issues_review_repair_or_accept_and_skips_busy() {
        // Human gates never auto-fire: task_review, test_failed, awaiting_acceptance
        // have no auto-command; a busy project is skipped even at `ready`.
        let items = vec![
            snapshot("review-1", "task_review", ""),
            snapshot("failed-1", "test_failed", ""),
            snapshot("accept-1", "awaiting_acceptance", ""),
            snapshot("busy-ready", "ready", "requested"),
        ];
        assert!(auto_advance_commands(&items, &DEFAULT_PIPELINE_STAGES).is_empty(), "human-gated/busy phases must not auto-advance");
    }

    #[test]
    fn auto_handoff_flag_defaults_off_and_round_trips_when_set() {
        // Existing configs without the field keep loading (default off).
        let base = json!({"schema":"ao-reason-config/1","mode":"real","role":"controller",
            "deployment":"d","state_dir":"s","nodes":[]});
        let cfg: crate::config::Config = serde_json::from_value(base.clone()).unwrap();
        assert!(!cfg.auto_handoff, "auto handoff is opt-in (default off)");
        let mut on = base;
        on["auto_handoff"] = json!(true);
        let cfg: crate::config::Config = serde_json::from_value(on).unwrap();
        assert!(cfg.auto_handoff);
    }
}
