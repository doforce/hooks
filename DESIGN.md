# git 分支钩子服务 可行性设计

结论：可行。核心机制我在本机全部跑通了，包括远程探测、进程组超时、崩溃重启收割、单实例锁、webhook 触发。没有一项需要第三方 crate。

调研用的可运行原型在 `/root/build/hookspike`，零依赖，含手写 JSON 解析器，构建 0.9 秒。下面的数字都来自这台机器的实测。

## 最终形态

结论已定：要更新目录，所以两种形态都实现，用 `sync` 字段选。

| `sync` | 触发后做什么 |
| --- | --- |
| `"run"`（默认） | 只检测 sha 变化，在目录里跑命令，不动目录里的文件 |
| `"checkout"` | 先把分支 tip 取进目录，再跑命令；`clean: true` 时先 `git clean -qxdf` |

不做的形态：主动把事件推给别的系统。本机不需要跨机器，而且那要手写 HTTP 客户端。

checkout 的坑见下面第 8 节。

## 已实测的机制

### 远程分支探测

`git ls-remote --heads <url> refs/heads/<branch>`，一次往返拿到 sha。

| 场景 | 实测结果 |
| --- | --- |
| github 单分支 | 1.0 到 1.9 秒 |
| github HEAD | 1.6 到 1.8 秒 |
| 全量 refs | 1.6 秒 |
| 分支不存在 | **退出码 0，无输出** |
| 仓库不存在 | 退出码 128，stderr `Repository not found` |
| 私有库无凭据 | `GIT_TERMINAL_PROMPT=0` 时立即报 `could not read Username`，不卡 |
| 私有库无凭据无此变量 | 会挂住等输入，必须设 |
| 黑洞 IP | 无超时控制时挂到外部 timeout，20 秒那次是我自己 timeout 掐的 |
| 6 个仓库并发 | 总计 2.3 秒 |

单分支和全量耗时一样，说明这 1 秒不花在传数据上。curl 分量显示 TLS 握手 326 ms，首字节 639 ms，剩下是 git 自己的开销。结论是别费心做批量或协议优化，时间由握手决定，N 个仓库就是 N 个连接。

按这句结论，每轮探测全并发即可，不需要请求合并。

分支不存在返回 0 这一条要单独处理。不能把空输出当成功然后写状态，否则分支被删掉会静默失效。要区分三种结果：`Sha`、`Gone`、`Err`。

### 命令执行与超时

这块是真麻烦的地方，我踩到了坑，也验证了正确的做法。

| 做法 | 实测 |
| --- | --- |
| `setsid -w /bin/sh script` + 脚本里回写 pgid | 可用，但 wrapper 先 fork 再让脚本写环境变量文件，读它有竞态，需要 5 ms 轮询兜底 |
| `Command::process_group(0)`（std，Rust 1.64+） | **推荐**。pgid 直接等于 child pid，不需要 setsid 二进制，也不需要读文件 |
| 父进程正常 exit 后不管后台子进程 | **子进程被遗弃且继续跑**（实测 `sleep 300` 留存） |
| `kill(-pgid, TERM)` 后 0.8 秒再 `KILL` | 组内普通后台任务全部消失（实测 `sleep 60` 无残留） |
| 崩溃恢复：把 pgid 写进 `running/<job>.json`，重启时读到就组杀 | 实测 `kill -9` 后重启完成收割 |

结论：用 `process_group(0)`，把期望的 pgid 写盘，用组信号做超时和退出，重启时先扫一遍 `running/`。

kill 走 `kill(2)` 的话有两条路。一是 `extern "C" { fn kill(pid: i32, sig: i32) -> i32; }`，std 允许声明外部符号，不需要 libc crate。二是走 `/bin/sh -c 'kill -s TERM -- -PGID'`，实测 dash 和 coreutils kill 都支持 `--`，不加 `--` 时 dash 报 `Illegal option`。推荐 FFI，省一次进程创建。

### 单实例与信号

- 单实例锁：`File::try_lock()` 是 std 的，Rust 1.89 稳定。实测第二个进程拿到 `would block` 错误。不用 flock 二进制，不用 libc。
- 信号：std 没有注册信号处理器的接口。两条路都验过。声明 `extern "C" fn` 传地址给 `signal()` 可以工作，实测 SIGTERM 后能组杀子进程再正常退出。另一条是完全不装处理器，靠内核默认的终止行为，但那样 TERM 到来时子进程组会遗留，只能靠下次启动收割。
- 建议装处理器，SIGTERM 与 SIGINT 各一个，标志位翻转，主循环看到就组杀所有活动任务。这样 systemd 停服务时干净。
- 原子写 ground truth：`write tmp` 然后 `rename`。实测这个模式在 state 文件上工作正常。

### webhook 接入

std 的 `TcpListener` 加 130 行手写 HTTP 头解析，够用。实测 `curl /hook/main` 返回 202，220 毫秒内触发了一次拉取并跑完命令。

关键设计取舍：webhook 只当"立刻再查一次"的提示，不解析 body，不验签，不需要 secret。因为收到请求只会让下一轮探测提前，sha 比较仍然是真的判断点。伪造请求最多让服务多查一次远程，不改任何状态。这是无依赖方案里安全上最省事的选择。

如果哪天要验 GitHub 的签名，就需要 HMAC-SHA256，那个是 200 行手写，能做到，但建议放到二期。

## 架构

单进程，三条执行线。

| 线 | 职责 | 阻塞点 |
| --- | --- | --- |
| 主线程 | 调度轮，200 ms 一跳，收集到期的 job 和 webhook 队列 | 无阻塞调用 |
| 探测 | 每 job 一次 `ls-remote`，带 60 秒硬超时 | 子进程等待 |
| 运行 | 组内跑命令，带 `timeout` 硬超时 | 子进程等待 |

规则：
- 同一 job 永不并发，job 正在跑就跳过它的探测。
- 不同 job 之间全并发，一个慢任务不能拖住别人。
- 全局并发上限可配，默认 8，超了就推迟到期时间。

## 数据形状

先定类型，逻辑才短。两半：不可变的 `Job`，可变的 `JobState`。

```rust
struct Job {
    id: String,           // 状态文件里的键，配置里必须唯一
    url: String,
    branch: String,
    dir: PathBuf,         // 命令的 cwd
    commands: Vec<String>,// 空则配置错误
    poll: Duration,       // 默认 60s，下限 5s
    timeout: Duration,    // 默认 1800s
    retry: Duration,      // 失败后最短重试间隔，默认 30s
}

// 一个 job 在一段时间里只能处于一个状态，用枚举而不是三个布尔
enum JobState {
    Idle { acked: Option<String> },   // acked 是最后一次成功处理过的 sha
    Polling,
    Running { sha: String, pgid: i32 },
    Backoff { until: Instant },
}
```

状态机：

```
Idle --poll 到期--> Polling
Polling --同 sha--> Idle
Polling --新 sha--> Running
Polling --Gone/Err--> Backoff
Running --退出码 0--> acked = sha --> Idle
Running --非 0 或超时--> acked 不变 --> Backoff
```

只有 "退出码 0" 这一条边会推进 `acked`。实测两种情形：`main` 任务成功后下一轮打印 unchanged 没有再跑；`flaky` 任务退出码 3 后每轮都重试且不推进。这两条正是你要的语义。

`Gone` 和 `Err` 不推进也不清空 `acked`。分支被删又重建时会自然变成一次新变更。

"新 sha 就重置失败计数" 与 "REMOTE 抖动" 的相互作用是唯一容易写错的地方。规则是：每轮重新读远程，不要缓存"上次探测失败"这件事本身。

## 配置

配置是人手写的，用 YAML。状态、事件、运行记录是程序写的，继续用 JSON，一行一条方便 grep。两种语法共用一个 `Value` 值树，所以不存在两套词汇。

```yaml
state_dir: state
log_dir: logs
keep_run_logs: 30
keep_event_logs: 90
jobs:
  - id: site-main
    url: git@github.com:me/site.git
    branch: main
    dir: /srv/site
    poll: 30
    timeout: 600
    run:
      - make build
      - systemctl reload nginx
```

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| id | 是 | 唯一，做状态键与日志名 |
| url | 是 | 原样传给 git，支持 ssh 与 https |
| branch | 是 | 只写分支名，程序补 `refs/heads/` |
| dir | 是 | 执行 cwd，启动时检查存在 |
| run | 是 | 字符串或列表，依次执行，任一非 0 中止 |
| poll | 否 | 秒，默认 60，低于 5 报错 |
| timeout | 否 | 秒，默认 1800 |
| retry | 否 | 秒，默认 30 |
| max_attempts | 否 | 默认 5，达到后停止重试并写 `gave_up` |
| sync | 否 | `run` 或 `checkout`，默认 `run` |
| clean | 否 | 仅 `checkout` 可用，先 `git clean -qxdf` |
| keep_run_logs | 否 | 天，覆盖全局运行日志保留 |
| keep_event_logs | 否 | 天，覆盖全局事件日志保留 |

校验在边界做一次就够，内部代码信任类型：未知键报错（防拼写错误静默生效）、id 重复报错、run 为空报错、dir 不存在报错。实测这套校验能把配置错误挡在启动时。

## 无依赖的代价，逐条说清

| 需求 | 做法 | 代价 |
| --- | --- | --- |
| JSON 解析 | 手写递归下降，约 300 行 | 无大整数精度，深度上限 32 |
| YAML 配置 | 手写子集解析器，约 250 行 | 不支持锚点、别名、标签、多文档，遇到就报错而不是猜 |
| HTTP 服务端 | `TcpListener` + 头解析 | 不支持 chunked，不支持 keep-alive，够用 |
| HTTP 客户端 | 不做 | 不能主动回调 |
| 日志轮转 | 按天分目录，按天删 | 不做按大小切分 |
| 文件监视 | 不做 | 用轮询，你要的就是远程变化 |
| 加密验签 | 二期 | HMAC-SHA256 手写约 200 行 |

## 日志轮转

不依赖 logrotate。运行输出按 `logs/<job>/<日期>/<时刻>-<sha>.log` 落盘，事件按 `logs/events/<日期>.jsonl` 落盘，保留就是删目录。

- 启动时清一次，此后每天日期变化时清一次，所以跑几周也不会漏。
- `keep_run_logs: 2` 表示留下今天和昨天。
- `keep_event_logs` 可逐作业覆盖。作业保留更短时，只从旧的事件文件里删掉它自己那几行，别的作业的历史不受影响。
- 一天文件写满就关掉句柄再删，保证跨平台也能删掉。删之前先写临时文件再改名，崩溃不会截断历史。

## 已知的坑

1. **分支不存在退出码是 0。** 必须按空输出判 Gone。
2. **私有库无凭据会挂住。** `GIT_TERMINAL_PROMPT=0` 和 `GCM_INTERACTIVE=never` 必须设，ssh 还要 `BatchMode=yes`。
3. **相对路径的 state 目录会和 cwd 打架。** 我的原型第一版把脚本路径写进 state 目录，然后 `current_dir(dir)` 之后 `/bin/sh` 找不到脚本，四个任务全退出码 2。修法是启动时 `canonicalize` 一次，之后全部绝对路径。这个坑不写下来一定会再踩一次。
4. **状态目录不要配在被钩子目录里。** 命令里的 `git clean` 或 `rm -rf` 会把它删掉。
5. **root 跑别人的工作副本会撞 `safe.directory`。** 只影响 B 形态。本机已经有 `safe.directory` 配置，换机器要记得。
6. **后台子进程会被遗弃。** 主循环退出前必须组杀，否则重启后有两个进程跑同一份部署脚本。
7. **浅 fetch 的 `.git` 会长。** B 形态实测两次 `--depth=1` 后仍 1.5 MB，可以接受。`checkout` 不删未跟踪文件，需要的话显式 `git clean`，但那是删除数据，要单独开关。

## 分阶段

| 阶段 | 内容 | 验证 |
| --- | --- | --- |
| 0 | 单文件，A 形态，串行轮询，state 落盘 | 本地裸库改一次分支，命令跑一次，state 只前进一步 |
| 1 | 每 job 独立线程，组超时，`running/` 收割 | `kill -9` 后重启无残留进程 |
| 2 | webhook 提示接口，日志切分 | `curl` 到 sha 变化耗时小于 1 秒 |
| 3 | 可选 `checkout`（B 形态） | 目录 HEAD 跟随分支，失败时目录不变 |

每一阶段跑一个脚本把结果落在 `evidence/` 下，不要靠"看日志没问题"。

## 实施的分工检查点

- **阻塞第一步。** 配置解析和状态文件格式要先定，其他都依赖它。
- **可并行。** 探测模块、运行模块、webhook 模块互不共享写。三个文件三份。
- **共享可变状态。** 只有 `state.json` 和 `running/`。建议每个 job 一个状态文件，从结构上消除并发写，而不是加锁。
- **最小安全切分。** 第一阶段一个人写单文件最快，不要为了并行拆成三个还没长出来的模块。

## 已定的四件事

1. 目录要更新，所以 `sync: "checkout"` 是正式功能，不是二期。
2. 不设全局并发上限，每个 job 一个线程，互不影响。
3. 失败达到 `max_attempts` 后停止重试，写一条 `gave_up` 事件到 JSONL。分支再动就重新计数。
4. 不跨机器，不做服务端与 agent 分离，也不做鉴权。
5. webhook 只当「立刻查一次」的提示，不解析 body、不验签。是否执行命令仍然只看 sha 比较。

## 落地情况

四个提交，每步自带测试：

| 提交 | 内容 | 测试数 |
| --- | --- | --- |
| `feat(config)` | JSON 解析器、类型化配置、CLI | 31 |
| `feat(exec)` | 探测、进程组执行、状态落盘 | 26 |
| `feat(daemon)` | 调度、JSONL 事件、webhook、checkout、systemd | 33 |

跑起来才发现、单看代码看不出的三个缺陷，均已修复：

1. 配置里的相对路径被直接传给子进程，而子进程的 cwd 已经换成作业目录，`/bin/sh` 找不到脚本，四个作业全部退出码 2。修法是在配置边界就把路径转成绝对路径。
2. `--foreground` 与事件输出的开关接反，前台跑完全看不到事件。
3. 轮询间隔 600 秒的作业在等待里不理会停止标志，SIGTERM 后挂 190 秒才退。修法是按 100 毫秒切片检查。

另外把运行到一半被 SIGTERM 的作业定为「中断」，不计入失败次数。关机耗时从 5.07 秒降到 0.109 秒，原因是僵尸进程不能被杀，却被当成仍然存活。

---

调研中实际读了并影响决策的原则：`principle-subtract-before-you-add` 让我把 TOML、TCP 客户端、文件监视、输入鉴权全部从一期砍掉；`principle-exhaust-the-design-space` 让我先分出 A/B/C 三态再选；`principle-model-the-domain` 把"正在跑、等重试、已确认"三个布尔换成 `JobState` 枚举；`principle-make-operations-idempotent` 定下"只有退出码 0 才推进 acked"和"重启先扫 running/"；`principle-explain-the-number` 让我发现 1 秒探测时间由 TLS 握手决定，从而放弃批量优化；`principle-prove-it-works` 是所有数字的来源，每个机制都在本机跑过，不是读代码推断。
