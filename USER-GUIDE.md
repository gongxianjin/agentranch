# agentranch 用户手册（v0.2-win）

> 本手册与 v0.2-win 交付物对齐：Rust + egui 原生 Windows 管理端、随包 Python/Paramiko 网关、Linux 原生 Worker。旧版 Python/Web 入口已随本分支移除。
>
> **诚实边界**：本手册只描述已验证的能力。所有"已验证"均指本仓库 evidence 链背书的具体场景（详见附录 A），不泛化到未运行的环境。

## 1. 产品是什么

一个"Windows 管理 → Linux 真实执行"的跨机工作台：

```
Windows Manager（原生 GUI）          Linux Worker（192.0.2.10，示例部署）
┌─────────────────────────┐  SSH(Paramiko)  ┌──────────────────────────┐
│ agentranch.exe │ ──────────────> │ 原生 Rust ELF（owner-exec）│
│ + aw-cli.exe（同版配对）  │   signed start  │ → 真实模型调用 → artifact   │
│ + 随包 Python 运行时      │ <────────────── │ → signed terminal         │
└─────────────────────────┘  Store admission └──────────────────────────┘
```

- **项目工作流**（项目创建 → 设计文档导入确认 → 普通项目分步开发；高级拆分/审核/测试/返修/验收仍在诊断页）在 GUI 内闭环；
- **真实执行链**：GUI dispatch → Paramiko 网关 → Linux 原生 Worker → 进程内模型调用（TLS 证书锁定）→ artifact 回传 → Store admission → assignment 自动释放。
- **普通项目的边界**：当前 native `project-work-v1` 普通路径核验的是签名产物交付与文件完整性；文件生成成功不等于独立产品测试通过或人工验收通过。

## 2. 包内容（v0.2-win 冻结包）

冻结包目录名形如 `agentranch-0.3.0-windows-x86_64-release-<source-sha8>`，包含：

| 文件 | 作用 |
|---|---|
| `agentranch.exe` | GUI 二进制（双击启动） |
| `aw-cli.exe` | CLI/受管 worker 二进制（**必须与 GUI 同目录同版**） |
| `runtime/python/` | 随包 Python 3.14.3 + Paramiko 4.0.0（网关用，不装服务、不改 PATH） |
| `libsqlite3-0.dll` | SQLite 3.52.0 运行库（包内携带） |
| `BUILD-IDENTITY.json` | source sha / 双 exe sha256 / toolchain 绑定 |
| `PACKAGE-MANIFEST.json` | payload 字节数与 SHA-256、ZIP entry 核对 |
| `README.md` / `PACKAGE-NOTES.txt` | 包内说明 |
| `source-identity/`、`SOURCE-INVENTORY.json`、`PYTHON-RUNTIME-INVENTORY.json`、`third-party-licenses/` | 审计身份与许可证 |

## 3. 安装与首次启动

1. 解压 ZIP 到任意本地目录（无需安装器；SmartScreen 警告见 §9）。
2. 保留完整解压目录，不要只复制 exe，也不要用其他版本的文件拼接。`agentranch.exe` 与 `aw-cli.exe` 同目录；真实 Worker 准备还需要随包的 `tools/paramiko_provision.py`、`tools/paramiko_gateway.py`、`runtime/python/` 和 `tools/` 下已审核的资产清单、known_hosts、TLS 证书。仅含 exe/DLL 的界面验收目录不是可连接 Worker 的完整程序包。
3. 双击 `agentranch.exe`（默认 real 模式，首次打开连接设置窗口），或在终端：

```powershell
.\agentranch.exe                        # 默认 real 模式（双击同此）
.\agentranch.exe --local                # 显式 local 模式（本地诊断，受控 fixture）
.\agentranch.exe --real --state-dir "D:\ao-state\real-221"
```

- `--state-dir` 必须后跟非空路径，不能重复；未知参数显示启动错误而非静默忽略。
- 默认状态目录：local `%LOCALAPPDATA%\agentranch\local`，real `...\real`。
- **local/real 状态身份不同，不要复用账本**；状态目录含 SQLite/锁/身份文件，处理故障先备份。

## 4. 快速上手：模型配置 + Worker 配置机到真实结果页面（real 模式）

普通项目页只显示三段主路径（①新建项目 → ②定稿设计 → ③提交项目）；"现在做："一行直接告诉你下一步点哪里；出现 ⚠ 需要处理 卡片时先按它的说明处理。任务拆分、手动开发、独立测试、返修和人工验收属于“高级 · 本地诊断”，不属于普通 real-mode 主路径。

主页面优先显示项目流程，然后是“模型实时输出（SSE）”；Worker 只保留紧凑状态和“连接设置”入口。首次以 real 模式启动时会自动打开一次设置；之后点“连接设置”随时打开。弹窗分两个独立区域：

**模型配置（3 项）**

1. 模型服务地址（第三方模型 HTTPS origin，不带路径；中性标签不表示新增供应商协议支持）；
2. API key；
3. 默认模型。

**Worker 配置机（按角色，四台）**

角色固定为拆分 → 开发 → 测试 → 审查，四台各一台，每台三项（IP、账号、密码）：

1. IP（IPv4）；
2. 账号（通常为 root）；
3. 密码。

新建工作台默认带一台“拆分”Worker 的空表单；点“＋ 添加 Worker”按拆分 → 开发 → 测试 → 审查的顺序追加下一台，四个角色都配置后按钮不再可加。每台右侧的“移除”可删掉该角色，重新空出该角色再添加。

> **当前版本边界**：只有列表中的第一台 Worker 会被连接并执行任务；其余角色仅保存配置，尚未参与调度。四角色按阶段自动流转属于后续版本能力，不要据此判断“四台已在协作”。

- **明文显示并保存到本机 SQLite**：模型 API key、每台 Worker 的密码在输入框中直接显示。模型配置与 Worker 列表写入当前状态目录的 `connection-settings.sqlite`，不加密、不使用 Windows 凭据管理器。点击“保存配置”或“自动准备并连接 Worker”时都会保存。
- 连接凭据的明文配置在本机设置数据库中；不是任务账本、日志或诊断包的一部分。
- 关闭弹窗会清空本会话内存中的密码与 API key，但**已保存的明文配置仍在磁盘上**，重开程序会完整恢复。保存或恢复配置不代表 Worker 已连接。
- 更改服务地址会清空已恢复的 API key，需为新地址重新填写；重开弹窗不会覆盖未保存的普通字段。保存/读取失败会明确提示，不会静默退回默认值。小窗口内表单可滚动，保存、准备、关闭按钮在表单之外。
- 旧版 `connection-settings.json` 仅在 SQLite 数据库不存在时读取；下一次保存会写入 SQLite，旧文件保留原样。若 SQLite 数据库本身已损坏，不会退回旧 JSON；关闭 Manager（以及正在使用同一状态目录的 daemon），将损坏的数据库移到状态目录之外备份，再重新填写并保存。
- 校验规则：至少一台 Worker；同一角色只能出现一次；Worker `id` 与 IP 不得重复；密码与 API key 非空且有长度上限。

点“自动准备并连接 Worker”会先保存配置；保存失败时不发起准备。随后 Manager/随包 Helper 会自动完成 root 身份验证、普通 Linux 用户发现、目标用户 home/`.ssh`/`authorized_keys` 初始化、公钥追加安装、Worker/loader 上传、配置生成、资产与远端身份预检，并在本次 Manager 状态目录内激活生成的连接。缺失路径会自动创建；这三个对象的 owner/必要权限会自动修复，保留已有公钥，不递归改动用户文件。不需要手工 chmod/chown。非正规文件、符号链接或其他普通用户拥有的路径仍会阻断；SSH/TLS 校验不变。普通用户不需要选择或编辑 `gateway.json`。

远端预检还必须通过只读 `aw-cli --capabilities`：Linux Worker 需要声明 `project-work-v1`、模型 token 帧与 `AO-LIVE/1` 输出能力。仅版本号、文件哈希或旧版 `--help` 正确不能判为项目就绪。打包 provisioning 资产时须同时提供 `--linux-build-input` 与 `--linux-build-result`，将本次源码和 Linux Worker 输出绑定。能力声明和构建记录不等于真实模型/SSE 已通过；仍需实际任务验证。

下面是产品操作顺序；本仓库的 local/fixture 回归不证明真实跨主机 onboarding、真实模型调用或生产 readiness：

1. **连接 Worker**：填写上面的模型配置与至少一台 Worker（按角色可配到四台），点击自动准备；Windows 只负责控制和显示，任务、模型调用与资源门禁在 Linux Worker 上执行。
2. **创建项目**：GUI 内新建项目；onboarding 成功不会自动创建空项目。
3. **导入设计文档**：UTF-8 `.md`/`.txt`，上限 256 KiB。检查显示的版本 U、文件名、完整文本、小写 SHA-256，确认无误后点"确认此上传版本"。版本/哈希过期时确认会被拒绝。
4. **提交项目**：确认设计文档后，普通 real-mode 用户直接点击“提交项目”。只有当前 Manager 会话的自动准备、生成 Gateway、本地激活和远端 preflight 门禁都存在时才允许提交；“Worker 已连接，可提交项目”不等于模型或业务结果已完成。顶部状态与普通页按钮共用当前快照的就绪判断：准备或提交待回执、已有执行中/UNKNOWN 项目、当前凭据不可用、预检未通过或名额占用都会阻止新提交，并在页面说明原因；旧的已准入结果不会盖过另一任务的阻塞状态。名额占用时应查看现有任务和回执，不是反复准备 Worker、手动释放或自动重跑。
5. **查看结果**：只有 Store admission、完整终态证据和 artifact 校验全部通过后，才可把结果显示为已准入；未产生终态证据时保留执行中或 UNKNOWN，不自动重跑或手工释放。
6. **确认释放**：正常结束时 assignment 自动释放、used_slots=0；无需也不应手工释放。

### 执行活动与模型实际输出

**固定位置：项目工作流 → 选择项目 → 详情顶部流程卡下方“模型实时输出（SSE）”。** 输出区在提交前就显示；未建项目时欢迎页也说明该入口。任务提交被接受后，会自动选中对应项目并回到详情顶部一次，之后手动滚动不会被每帧拉回。

- 尚未提交：提示确认设计文档后点击“提交项目”，不会伪造连接或正文。
- 已提交但尚无正文：在正文区显示“等待首段正文”；连接状态和实际收到正文分开说明。
- 已有任务但本次会话没有实时正文：明确提示“不会回放历史输出”，请查看结果核对和操作回执，不要重复提交。
- 任务结束且未收到正文：明确说明本次没有正文，不继续显示等待首段。

收到正文后，该区显示当前请求的实际内容和下面三个独立字段；项目列表仍显示本次请求的 compact 执行徽标。切换项目不会清除当前输出，返回原项目时仍按请求和项目显示对应正文。页面只保留当前会话最近一次请求，关闭重开后不恢复正文，不提供历史回放。

- **输出通道**是 Manager 本地收到的显示状态：已提交等待连接、已连接等待正文、已连接并收到正文、中断、模型输出已结束、已结束。它只描述本地展示事件，不证明 Worker、供应商或模型仍然存活。
- **阶段时间线**会区分步骤开始/保存、模型连接、首字节、产物写入和 Worker 心跳；心跳只表示受管进程仍在报告，不会被当作模型正文，也不会重置模型字节空闲超时。
- **最终任务结果**只由最终任务回执及其证据路径决定：尚未返回、完成、失败、已取消或结果未知。收到 `Error` 不会直接把任务标成失败；“模型输出已结束”也不等于任务完成。SSE 面板内最终结果只列一次；终态回执到达后不再保留等待最终结果的阶段说明，已收到的正文、实际错误及截断提示仍保留。
- **下一步**是固定的本地操作提示，不是远端健康判断：等待正文/回执、继续查看实际输出、等待最终证据、查看操作回执、以取消回执为准，或在未知时保留名额。未知结果不得手动释放名额，也不会自动重跑。
- 正文按实际收到的内容逐段显示为纯文本，不执行模型生成的 HTML，不伪造进度或思考过程。
- “已接收正文”统计 Manager 回调收到的 UTF-8 bytes / KiB，不是 token 数。提交时刻标为 UTC；耗时和最近正文时间来自 Manager 本机，不能证明远端仍在运行。
- 默认跟随最新；向上滚动后暂停跟随，出现“有新内容”时可点“回到最新”。正文仍可选择；也可点“复制全部”把本次会话收到的全部正文写入剪贴板，或点“导出为 .txt”另存为本地文本文件（导出内容严格等于实际收到的正文，不补写、不回放历史）。
- 页面最多保留前 1 MiB 正文；超出时明确提示“展示已截断”。这只限制显示，不替代或停止既有终态、退出证据、产物校验流程；未展示的正文不会回放，完整内容必须通过最终产物核对。
- 任务完成时仍需核对产物目录和操作回执；失败、取消和未知分别按各自回执处理，不根据局部正文推断任务结论。

### 结果核对摘要

普通项目页的“项目提交”卡会显示只读的“结果核对”摘要，分开说明四件事：

- **最终任务结果**来自最终任务回执，表示任务是完成、失败、已取消、结果未知，还是尚未返回。
- **准入状态**不是最终任务结果的同义词。只有已有 `owner_admission=admitted`、完整 `exit_proof` 和非空 `artifact_dir` 同时满足时，页面才显示“已准入”。因此 `done` 但证据不完整时会显示“完成 / 未准入”，不能据此宣称成功交付。
- **产物目录**是回执/Store 记录的实际路径。`已准入` 且本地目录仍在时，页面会列出核心在准入后写入的每个文件及其大小，并提供“打开产物目录”按钮（在系统文件管理器中打开该文件夹）。目录被移动或删除后，页面仍保留路径作为如实记录，但不再提供打开动作——路径本身不构成远端存活或验收证明。没有可用路径时显示“尚未物化”。
- **回执提示**告诉你下一步：完成时核对产物目录和操作回执；失败时查看回执且不会自动重跑；取消时以最终取消回执为准；未知时显示“名额保留”，不得手动释放或自动重跑；运行中则等待最终任务回执。

同一项目同一文档版本的普通开发会按预览出的步骤逐步执行。项目页会显示“已完成/待执行/结果未知/待本机保存”的进度；点击“继续开发”只派发下一个未完成步骤，已准入步骤不会重跑。全部步骤完成后，提交入口保持关闭；如需变更，请导入并确认新的文档版本。

- **已证明失败**：有完整退出证据且名额已释放时，项目页显示真实失败原因，并提供“重试项目”；重试只执行当前失败步骤，不会自动重跑后续步骤。
- **结果未知（UNKNOWN）**：没有可信远端终态时保留名额，不自动重跑。重启 Manager 后，系统只读取所选历史 Controller 账本显示占位，不恢复旧 SSH 授权，也不会把历史配置冒充当前已认证连接。先使用“查询 Worker 账本”或“接管已证明的结果”（当前会话重新认证后），或由操作者明确点击“放弃任务”释放本机名额；放弃不证明远端已经停止。
- **重启后继续**：明确放弃并重新准备 Worker 后，系统从同一项目、同一文档版本的下一个未完成步骤继续；旧步骤的准入文件会从项目账本恢复，不读取用户可能修改过的旧输出目录。
- **产物尚未物化**：如果远端结果已准入但本机写盘失败，页面保留“待本机保存/产物尚未物化”，提交按钮不会重新派模型；磁盘恢复后使用“恢复本机已准入产物”。系统会创建新的不可变产物快照，不覆盖旧快照，也不会把输出目录中的额外文件带入结果。

结果摘要跟随当前项目，不会把其他项目的状态、正文或产物路径带到当前页面。产物只在“已准入”且目录存在时可从页面直接打开；模型正文可在面板上“复制全部”或“导出为 .txt”，导出内容严格等于本次会话实际收到的正文。仍不提供历史回放：关闭工作台后正文与导出入口都不恢复。`ModelFinished` 和 live `Error` 仍不会替代最终任务结果权威。

这些行为有本地合成与 headless egui 测试覆盖，不代表当前版本已通过实际 Windows Manager、Linux Worker、真实供应商、provider/model、浏览器或 clipboard 验收。

“高级 · 本地诊断”仍保留旧的任务拆分、审核、手动开发、独立测试、返修和人工验收控件；它们不作为普通 onboarding 提交项目的前置步骤。

真实跨主机闭环仍待具备匹配版本 Worker 包、固定 known_hosts、TLS 信任材料和新的授权凭据后执行；当前文档不把历史 evidence 或本地 fixture 结果当作本次真实验收。

## 5. CLI（aw-cli.exe）

```powershell
.\aw-cli.exe --help
.\aw-cli.exe check --config .\config.json            # 仅校验配置，不探测外部
.\aw-cli.exe local-check --state-dir "$env:LOCALAPPDATA\agentranch\local"
.\aw-cli.exe mcp --config .\config.json              # stdin/stdout 协议，勿混入日志
.\aw-cli.exe runner --config .\config.json --once
.\aw-cli.exe runner --config .\config.json --stop-on-stdin
.\aw-cli.exe controller --config .\config.json --once
```

- `--once` 与 `--stop-on-stdin` 互斥。
- CLI 非零退出码时保留 stdout/stderr 与状态目录；不要靠重跑或删账本把 UNKNOWN 当成功。
- real 模式不会静默回退 local；配置存在 ≠ 执行链就绪。

## 6. Linux Worker 侧配置（部署者）

real 模式需要受信任配置提供网关与 Worker 依赖。已验证部署形态（示例 .221）：

- **内部网关配置**（`native-ssh-gateway/1`）：由 Manager 在本次 provisioning 状态目录内生成并校验；普通用户不需要接触。其字段包括 host/port、发现的普通用户、known_hosts 固定路径、worker ELF sha256/bytes、deployment 目录、`launch_mode`（direct / delegated-user-service）、可选 `remote_library_path/sha256/bytes`（LD_LIBRARY_PATH 注入）。
- **Worker 配置**（`native-worker-config/1`）：cgroup_root_mode（explicit / current-unit）、expected_worker_timeout_secs 等；字段校验规则见 `packaging/ssh-loader-path.txt`。
- **准入链**：worker ELF 身份 → signed start → 原生 owner-exec（cgroup 隔离）→ signed terminal evidence → Store admission → assignment 释放。传输层退出码/算术超时不释放槽位，Store 只认完整签名原生终态证据。
- **模型端点**：进程内调用，TLS 证书锁定（cert pinning），请求凭据不进 argv 或日志。
- **凭据边界**：API key 和 Worker 密码按本机设置保存规则明文存入 `connection-settings.sqlite`，不写入任务账本（`controller.sqlite`）、`gateway.json`、验收证据或日志。准备 Worker 时，账号密码与 API key 通过有界 `AW-WORKER-ONBOARDING/1` 帧协议经 stdin 传递；普通用户 SSH 私钥由 Helper 生成并只经结果管道交给 Manager，不落普通文件。

## 7. 可观测性与验收证据

真实会话的判定不靠界面绿灯，靠 evidence 链（`dist/` 会话目录，.gitignore 排除、本地保留）：

| 证据 | 含义 |
|---|---|
| `evidence/result.json` | harness 判定（PASS_MANAGER_PROJECT_CLOSURE） |
| `evidence/manager-state/manager-diag.log` | 3 事件（gateway_configured / dispatch_result / artifact_materialized），run_id 匹配 |
| `evidence/store-acceptance.json` | 独立复刻（inspect_project_store 重推）PASS |
| `evidence/manager-state/artifacts/<run_id>/` | 结果 artifact（含 sha256 链） |
| `evidence/browser-render-check.json` | 渲染核验 RENDER_OK（辅助 sanity） |
| `model_evidence`（DB） | 模型 status/elapsed/request·response sha256 |

验收工具：`tools/live_project_closure.py`（含 `inspect_manager_diag` diag gate、`inspect_project_store` 独立复刻）。回归基线：Rust 388/388、Python 119 passed 1 skipped。

## 8. 安全边界（务必遵守）

- 不要手工修改 SQLite、身份文件、文档哈希、审批字段来绕过阶段门槛。
- 不要把历史报告/旧 attempt/旧审批当当前执行证明。
- 关闭 GUI 只停本地工作台，不等于远端任务已取消。
- SSH：Paramiko RejectPolicy + 安装者提供的固定 known_hosts，不弱化、不 TOFU、不猜 key；禁止从旧日志恢复秘密。
- Worker 密码与 API key 按上面的规则明文保存到本机 `connection-settings.sqlite`；准备时经受控管道传递。普通用户 SSH 私钥不按连接配置保存。明文配置不能替代当前会话认证。
- 未配置、未实现、执行失败、证据未建立是不同状态；按阻塞原因处理，不伪装成功。
- 已验证场景之外（其他主机/用户/模型端点/平台）一律视为未验证。

## 9. 常见问题

| 现象 | 处置 |
|---|---|
| 找不到 worker | 确认 `aw-cli.exe` 与 GUI 同目录同版，勿从 PATH 拼接 |
| 状态模式不匹配 | 保留原目录作证据，用正确 `--state-dir`，勿删文件强启 |
| real 未就绪 | 诚实失败路径：检查受信任配置、节点准入、AO/Reason 依赖，以实际探测与退出证据为准 |
| SmartScreen 警告 | 包未签名，属预期；无签名声明 |
| dispatch 后无 artifact | 检查 manager-diag.log 事件与 result.json status；中间截图外观不代表流程失败（已实证） |
| 中间状态"新项目"字样 | 输入框默认值，非占位符；不代表未创建 |

## 10. 已验证边界与未覆盖项

**当前树已验证**：Windows 本地 Rust/Python focused 与 formal fixture regression；六字段 CLI 契约、秘密帧边界、当前 provisioning output/ledger 绑定、失败不 dispatch、Store 证据结构校验和 GUI 产品路径测试。它们只证明代码在已覆盖的本地条件下按门禁工作。

**明确未覆盖**：真实 SSH/root UID 0、普通用户发现与公钥安装、匹配版本 Worker 部署、远端 preflight、真实模型认证/生成、签名终态证据、真实 Store admission、artifact materialization，以及打开并交互验证成都 HTML；这些均为 NOT_RUN/UNVERIFIED，不能用历史 evidence 或 local fixture 代替。

真实跨主机闭环仍待具备匹配包、known_hosts、TLS 与新授权材料后执行。

## 附录 A：历史材料索引（不代表当前树或当前环境已验收）

历史 `dist/` evidence 仅作为审计材料保留。除非同一源树、同一包身份、同一信任材料和同一运行记录被重新核对，不得把历史 run_id、artifact、模型响应或 Store 状态当作当前成功依据。

## 附录 B：术语

| 术语 | 含义 |
|---|---|
| Store | worker 侧准入/槽位账本；只认完整签名原生终态证据 |
| assignment / used_slots | 一次派发的占用与释放；正常闭环自动归零 |
| signed start/terminal | Worker 启动/终态的签名证据帧 |
| owner-exec | Worker 以资源属主身份原生执行业务子进程的入口 |
| diag gate | harness 对 manager-diag.log 三事件的永久门槛 |
| 冻结包 | source-inventory + build-identity + 双 exe 同目录的不可变交付目录 |
