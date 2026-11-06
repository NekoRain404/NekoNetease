# NekoNetease 综合审计报告

审计日期：2026-11-04。基线：`e5ffd96`，工作区版本 `0.2.0`。范围覆盖 Rust 工作区、Slint UI、SQLite、网络与账号、音频及 libmpv、缓存、桌面集成、发布流程和依赖。

初始审计发现 **22 项缺陷或功能缺口：1 项 P1、20 项 P2、1 项 P3**，包括一项实际测试暴露的 CI 配置缺陷。随后按用户授权推进产品整改及 MV 交互优化。下文保留原始发现与当时验证证据；当前实现和验证状态以末尾的整改记录为准。另列依赖告警、本地 IPC 信任边界和未经性能实测的优化机会。“静态确认”表示已核对实现及调用路径，不等同于执行过整机复现。

优先级含义：P1 为应优先阻断发布的内存安全问题；P2 为影响正常功能、数据一致性、可用性的问题；P3 为有限输入或环境下的兼容性问题。优先级反映本项目影响，不直接照搬第三方漏洞库的严重性。

## 1. 优先修复：生命周期、播放和数据库一致性

### F01 · P1 · libmpv 唤醒可能使用已释放的句柄

- 位置：[worker.rs:68](../crates/nekonetease-video/src/worker.rs#L68)、[player.rs:184](../crates/nekonetease-video/src/player.rs#L184)。
- `WakeHandle::wake()` 从 Mutex 复制地址后立即释放锁，随后才调用 `mpv_wakeup`。worker 可以在两者之间 `clear()`、退出并销毁 `Mpv`。锁目前只保护地址读写，没有保护 FFI 调用期间的句柄寿命。
- 正常 `shutdown()` 先发送 Shutdown 再唤醒；worker 若正在消费命令，可能无需本次唤醒就开始退出。调用方读到 `Some(address)` 后被抢占，随后恢复时即可调用已销毁对象。并发发送命令也有同样窗口。
- 影响：退出或视频关闭时出现进程崩溃、未定义行为或内存破坏。未证明可被远程利用。
- 建议：持有地址锁直至 `mpv_wakeup` 返回，使 `clear()` 成为销毁前的屏障；同时核对 render 回调的注销和 join 次序。
- 验证：静态生命周期分析；本机 mpv `client.h` 明确禁止销毁 context 与其他 context 调用并发。回归需对 send/shutdown 的交错做受控验证，并在可用环境运行 sanitizer 压力测试。

### F02 · P2 · 音频队列仍有最后一块数据时，可能被误判为结束

- 位置：[buffered.rs:115](../crates/nekonetease-audio/src/player/source/buffered.rs#L115)、[buffered.rs:151](../crates/nekonetease-audio/src/player/source/buffered.rs#L151)、[voice.rs:468](../crates/nekonetease-playback/src/player/playback/output/voice.rs#L468)。
- 消费者先 `try_recv()` 得到 Empty，生产者随后发送最后 block 并写 `finished=true`，消费者再读取 finished，会走 Ended 分支。此时队列其实已经有音频。
- 影响：云网络及缓存播放可能截掉尾音、提前退役 source 或切歌。Release/Acquire 不会把之前的队列空判断变成原子快照。
- 建议：以通道 Disconnected 且已排空作为 EOF，或读取 finished 后再次检查队列。回归必须固定上述时序，并断言最后 block 被消费。
- 验证：最小 Rust 时序模型通过 barrier 固定上述交错，确实返回 Ended，此后仍能从队列取出 16384 个未播放 sample。它验证竞态逻辑，不是真实音频链集成测试。

### F03 · P2 · 目录清空后，重新扫描无法清理旧曲目

- 位置：[scan/mod.rs:190](../crates/nekonetease-app/src/library/scan/mod.rs#L190)。
- `walk.files.is_empty()` 直接调用 `after_completed` 并返回，跳过 `commit_scan` 的孤立记录清理和 library changed 通知。
- 触发：已扫描目录仍存在，但所有音频文件在应用退出期间被删除，再启动或手动重扫。
- 影响：不存在的歌曲及相关引用持续留在媒体库，反复重扫也不能修复。
- 建议：空扫描同样经过统一的 finishing/清理事务，同时保留对无法读取子目录的保护。回归覆盖“原有多首 → 空目录”及“无权限目录不能误删”。验证：静态完整路径确认。

### F04 · P2 · 批量扫描中断后，艺术家和专辑统计无法自动恢复

- 位置：[ingest.rs:83](../crates/nekonetease-store/src/database/queries/ingest.rs#L83)、[scan/finish.rs:61](../crates/nekonetease-store/src/database/queries/scan/finish.rs#L61)。
- bulk chunk 在关闭统计触发器的情况下导入，重建触发器后提交；全库统计重算仅在最终 finishing 执行。
- 触发：超过 20 首的扫描，在最后一个 chunk 提交后、finishing 前崩溃。下次扫描跳过尺寸和 mtime 未变的已提交文件，`to_scan=0`，因而 `bulk=false / any_changes=false`，不再重算统计。
- 影响：曲目存在但统计失真；新艺术家和专辑甚至被网格查询过滤掉，扫描“成功”不能修复。
- 验证：在 SQLite 内存库加载仓库全部真实 migrations 和真实 stats trigger SQL，模拟 21 首 bulk chunk 提交。得到 `tracks=21`，album 缓存 `(0,0)`、artist 缓存 `(0,0,0)`，`album_stats` 和 `artist_stats` 可见行均为 0。该验证覆盖数据库后果，未实际杀死扫描进程。
- 建议：在 chunk 提交事务中持久化 dirty-stats 标志，启动或后续扫描先补偿；或确保每个已提交 chunk 的统计始终一致。回归应在 chunk/finishing 边界注入中断，再执行无变化扫描。

### F05 · P2 · 退出时会把云歌曲位置写入 ID 相同的本地歌曲

- 位置：[shutdown.rs:29](../crates/nekonetease/src/shutdown.rs#L29)、[shutdown.rs:76](../crates/nekonetease/src/shutdown.rs#L76)、[source.rs:216](../crates/nekonetease-app/src/cloud_playback/source.rs#L216)。
- 退出保存无条件拿当前曲目 ID 更新本地 `tracks.last_position`。云歌曲 summary 的 ID 是远端 song ID，与本地自增 ID 不共享命名空间。
- 影响：两个 ID 相等时，无关本地曲目的续播位置被覆盖。周期保存已用非空 `file_path` 过滤，退出路径漏用了该规则。
- 建议：立即对齐周期保存的来源过滤，后续采用带来源的 Track ID 类型。回归使用同值的 local/cloud ID。验证：静态确认，实际发生需要 ID 重合。

## 2. 缓存、云歌单和同步

### F06 · P2 · 完整离线缓存仍依赖在线接口

- 位置：[playback.rs:240](../crates/nekonetease-app/src/cloud_playback/playback.rs#L240)、[playback.rs:293](../crates/nekonetease-app/src/cloud_playback/playback.rs#L293)。
- 普通播放先请求在线 stream ticket 和歌曲详情，成功后才进入磁盘缓存查询。在线解析失败时直接返回。
- 触发：歌曲已完整缓存，重启应用后断网，或断网切换另一首缓存歌曲。持有当前歌曲有效内存 ticket 的特殊路径不代表一般离线播放可用。
- 影响：README 中“离线缓存”的用户预期无法满足。底层 `open_cached_file` 测试不能验证真实播放入口。
- 建议：持久化必要元数据并优先查完整缓存，或提供在线解析失败后的缓存回退，同时保留账号、试用及权限语义。验证：静态调用顺序确认，未做整机断网测试。

### F07 · P2 · 短 HTTP 206 响应导致提前 EOF 和缓存截断

- 位置：[range_reader.rs:101](../crates/nekonetease-net/src/services/net/range_reader.rs#L101)、[range_reader.rs:169](../crates/nekonetease-net/src/services/net/range_reader.rs#L169)。
- RangeReader 接受短于请求区间的合法响应，但新请求起点仍按 64 KiB 向下对齐。读完短块后重新请求同一起点，再次拿到同一短块，当前位置已超出块长度，于是返回 `Ok(0)`。
- 最小条件：总长 180000 字节，服务器每次仅返回请求起点后的 4096 字节。读完 `0–4095` 后再次请求 `0–65535`，尽管总长已知，仍错误结束。
- 影响：播放失败或尾部丢失；复制到 EOF 的音频/MV 缓存可能把截断内容原子提交为成功文件。
- 建议：新区间必须覆盖当前位置；未达到已知长度不能返回 EOF，完成下载时也要核验长度。回归用真实 HTTP 服务连续返回短区间。
- 验证：通过 `#[path]` 直接编译未修改的生产 `RangeReader`，连接本机真实 HTTP 服务。完整区间对照读出全部 180000 字节；每次短回 4096 字节时，两次均请求 `0–65535`，`io::copy` 成功返回但只得到 4096 字节。缓存提交后果另由写入调用链确认，未调用真实 CDN 或用户缓存。

### F08 · P2 · 完整音频缓存下载没有并发、排队和重复限制

- 位置：[playback.rs:440](../crates/nekonetease-app/src/cloud_playback/playback.rs#L440)、[cloud_cache.rs:118](../crates/nekonetease-app/src/library/cloud_cache.rs#L118)、[main.rs:254](../crates/nekonetease/src/main.rs#L254)。
- 每次 cache miss 都脱离播放任务启动完整下载，并进入 `spawn_blocking`；没有 semaphore、同歌曲 single-flight 或切歌取消。缓存尚未完成时再次打开同曲也会重复下载。
- 影响：慢 CDN 下快速切歌/重新打开会积累下载、连接和临时文件，可能占满 32 个 blocking slots，拖延其他文件、解码或凭据操作。完成缓存的容量预算不能限制全部在途下载。
- 建议：设置下载并发和排队上限，按歌曲、账号及音质去重，明确取消策略和在途字节预算。回归覆盖快速切歌、同曲重入、超慢响应和退出。验证：静态无界任务路径确认，未进行池耗尽压力实测。

### F09 · P2 · 云歌单编辑成功后，刷新仍显示旧缓存

- 位置：[playlists.rs:31](../crates/nekonetease-app/src/cloud/playlists.rs#L31)、[playlists.rs:224](../crates/nekonetease-app/src/cloud/playlists.rs#L224)、[detail_order.rs:92](../crates/nekonetease-views/src/ui/playlists/detail_order.rs#L92)。
- 添加、删除、重排、重命名和标签等成功写入不失效详情缓存；只有封面上传显式移除缓存。UI 成功回调调用 refresh，再次命中最长 5 分钟的旧详情。
- 影响：删除后仍显示、添加后不出现、排序立即复原。用户据旧列表重复操作，可能再次覆盖刚提交的远端顺序。
- 建议：所有成功写操作按账号、generation、歌单 ID 失效；增加 revision，防止写入前发出的旧读取在写入后回填。回归经过真实应用门面与 UI 刷新路径，不只断言写接口被调用。验证：静态完整调用链确认。

### F10 · P2 · 同步忽略仅快照发生变化，后续可能覆盖本地删除

- 位置：[cloud_playlist_sync.rs:114](../crates/nekonetease-app/src/library/cloud_playlist_sync.rs#L114)、[cloud_playlist_sync.rs:286](../crates/nekonetease-app/src/library/cloud_playlist_sync.rs#L286)、[sync.rs:234](../crates/nekonetease-views/src/ui/playlists/callbacks/sync.rs#L234)。
- `records_link` 只比较名称，忽略云成员与旧 snapshot 的差异；当两端当前成员相同时，`is_empty()` 为 true，Apply 被禁用，不能更新基线。
- 复现：旧基线 `[A]`；本地和云端分别加入 B，当前都为 `[A,B]`，同步显示无变化但基线仍为 `[A]`。随后本地删除 B，再用 LocalWins，同步把 B 误当云端新增加回。
- 建议：将成员基线的变化纳入需要落库的计划；区分“无可见变更”和“无需保存快照”。回归按上述三阶段执行，断言第二阶段持久化及第三阶段保留删除。
- 验证：探针原样提取生产 `SyncPlan`、`plan_sync` 和 `rename_for`，第二阶段返回 `is_empty=true`，第三阶段返回 `added=[B]`、无保留本地删除的 conflict。它执行真实纯算法，UI 禁用 Apply 及快照未保存的后果由调用链确认，未操作用户数据库。

## 3. 评论和社交交互

### F11 · P2 · 发送评论时刷新或切换排序，会永久停在 Sending

- 位置：[load.rs:31](../crates/nekonetease-views/src/ui/comments/load.rs#L31)、[load.rs:171](../crates/nekonetease-views/src/ui/comments/load.rs#L171)。
- post 保存列表 token 并设置 `posting=true`；刷新/排序递增 token。发送完成后因旧 token 提前返回，没有清 posting，按钮一直禁用。
- 影响：服务器可能已接受评论，界面却卡住，关闭重开才能恢复。
- 建议：发送操作使用独立代次；请求结束应释放其拥有的 busy 状态，而不是借用列表读取 token。回归让写请求延迟完成，其间执行刷新/排序。验证：静态确认。

### F12 · P2 · 切换评论对象继承旧草稿、回复目标和发送状态

- 位置：[comments/mod.rs:62](../crates/nekonetease-views/src/ui/comments/mod.rs#L62)、[comments/mod.rs:163](../crates/nekonetease-views/src/ui/comments/mod.rs#L163)、[now-playing-bar.slint:305](../crates/nekonetease-ui/ui/layout/now-playing-bar.slint#L305)。
- open 调用的 reset 只清草稿计数，不清 draft/reply_to/posting；完整清理仅在 close。评论页面打开时仍能用底栏切换歌曲并打开另一评论对象。
- 影响：A 的草稿和回复 ID 带到 B，计数显示为 0；发送中的旧请求失效后，还会残留永久 busy。存在误向另一对象发内容或回复失败的风险。
- 建议：按 thread 独立保存草稿，或切换时完整重置，并保证发送生命周期隔离。回归直接 open(A)→open(B)，不经过 close。验证：静态确认。

### F13 · P2 · 收藏旧歌单的完成回调会覆盖当前歌单按钮

- 位置：[callbacks/detail.rs:241](../crates/nekonetease-views/src/ui/playlists/callbacks/detail.rs#L241)。
- 收藏/取消收藏回调无条件清 busy 并写 `cloud_subscribed(next)`，没有核对当前歌单 ID、详情 token 或账号 generation。
- 触发：收藏 A 未完成时返回列表并打开 B，A 的迟到结果改变 B 的按钮，下一次点击可能发出相反操作。
- 建议：回调校验完整资源 ID、详情代次及账号代次，busy 状态由具体操作持有。回归交换 A/B 请求完成顺序。验证：静态确认。

### F14 · P2 · 刷新旧歌单可能把其评论显示在新歌单上

- 位置：[detail.rs:455](../crates/nekonetease-views/src/ui/playlists/detail.rs#L455)、[detail_cloud.rs:61](../crates/nekonetease-views/src/ui/playlists/detail_cloud.rs#L61)。
- refresh(A) 在网络请求和封面解码后才读取当前 detail request。期间若打开 B，读取到的是 B 的 token，却继续请求 A 评论。评论发布只校验 token/account，没有校验 playlist ID。
- 主详情有 ID 防护，但独立评论任务仍可覆盖 B。
- 建议：刷新开始时捕获 request；评论加载及发布同时校验资源 ID。回归延迟 A 的刷新，在 B 打开后完成。验证：静态确认。

### F15 · P2 · 添加云歌曲的歌单选择器只读取服务器首 30 条

- 位置：[add_picker.rs:99](../crates/nekonetease-views/src/ui/playlists/callbacks/files/add_picker.rs#L99)、[favorites.rs:32](../crates/nekonetease-net/src/netease/client/favorites.rs#L32)。
- 只请求 Created 的 offset=0 并忽略 more；服务端每页 30 条，自建筛选发生在返回后。
- 影响：靠后自建歌单无法选择，首批混有收藏时可选数量更少。请求失败也只记日志，没有用户反馈。
- 建议：选择器分页，或按原始服务端页长读取全部，不能用过滤后的条数推进 offset；补充错误和重试。回归覆盖超过 30 条、首批混合来源、第二页错误。验证：静态确认。

### F16 · P2 · 会话列表错误的 Retry 可能重试右侧消息

- 位置：[messages-view.slint:59](../crates/nekonetease-ui/ui/views/social/messages-view.slint#L59)、[social/mod.rs:198](../crates/nekonetease-views/src/ui/social/mod.rs#L198)。
- 左侧会话错误调用统一 retry；只要此前选过 peer，Rust 分支就刷新右侧消息而非左侧会话。
- 影响：选中会话后，左侧加载更多会话失败，Retry 无法恢复该面板。
- 建议：拆分列表和线程的重试回调。回归同时保留选中 peer 和 conversations-error。验证：静态确认。

### F17 · P2 · 点赞的旧失败回调会回滚较新的成功状态

- 位置：[load.rs:250](../crates/nekonetease-views/src/ui/comments/load.rs#L250)、[like.rs:47](../crates/nekonetease-views/src/ui/comments/like.rs#L47)。
- 点赞允许连续操作，每次保存独立快照；失败回滚只核对行 ID 和索引，没有每行操作 revision。
- 触发：连续“赞→取消→赞”，第一次请求失败晚到，回滚覆盖第三次已成功的结果。
- 建议：同评论串行发送并合并意图，或增加 revision，仅最新失败可回滚。回归控制请求乱序完成并核对计数。验证：静态确认。

### F18 · P2 · 评论楼层只能读取前 20 条回复

- 位置：[client/discovery.rs:178](../crates/nekonetease-net/src/netease/client/discovery.rs#L178)、[load.rs:145](../crates/nekonetease-views/src/ui/comments/load.rs#L145)。
- 请求固定 `time=-1`、页大小 20；UI 忽略 `page.more`，没有楼层后续分页入口。
- 影响：回复数超过 20 时，其余内容无法访问。属于功能缺口，非请求失败。
- 建议：接时间游标、has-more、加载中及重试状态，展示已加载/总数。回归超过两页且时间游标存在重叠的楼层。验证：静态确认。

## 4. 桌面交互和文件兼容性

### F19 · P2 · 无参数二次启动无法唤起现有窗口

- 位置：[single_instance.rs:299](../crates/nekonetease-platform/src/services/platform/single_instance.rs#L299)、[tasks.rs:116](../crates/nekonetease/src/boot/tasks.rs#L116)。
- forward 只遍历 batches 建立连接；空文件列表产生零批，什么也没发却返回成功，二次进程退出。现有窗口的 raise 依赖收到连接后的回调。
- 影响：窗口最小化或隐藏到托盘时，再点启动器没有反应。
- 验证：外部 Rust 探针原样提取真实分批和编码函数，输出 `paths=0, batches=0`；空帧本可编码为 4 字节。未运行实际窗口。
- 建议：空列表也显式发送一帧；增加跨进程“无参数启动→raise”集成测试，不能只测 codec。

### F20 · P2 · 大批量文件打开被分帧后，各批互相覆盖播放队列

- 位置：[single_instance.rs:300](../crates/nekonetease-platform/src/services/platform/single_instance.rs#L300)、[tasks.rs:125](../crates/nekonetease/src/boot/tasks.rs#L125)、[playback.rs:75](../crates/nekonetease-app/src/library/playback.rs#L75)。
- 大于 64 KiB 的一次选择分成多连接；每个接收回调独立 spawn `open_files`，最终均执行 `queue.clear()` 再加入本批。
- 验证：真实分批函数探针中，1000 条路径总 payload=79889 字节，被拆为 820/180 条两批。静态调用链进一步确认：两批分别执行队列替换，最终只保留最后执行替换的其中一批，异步完成次序不一定等于发送顺序。未执行完整媒体导入。
- 建议：协议携带一次启动的事务 ID、分片序号及结束标记；聚合完成后只做一次队列替换。回归总 payload 超过 64 KiB，并让早期批次更慢完成。

### F21 · P3 · 中文或 emoji 的 MV 标题仍可能超过文件名字节上限

- 位置：[mv_cache.rs:257](../crates/nekonetease-app/src/library/mv_cache.rs#L257)。
- 文件名按最多 120 个 Unicode 字符截断，但 Linux 常见 NAME_MAX 限制的是字节，还需要预留扩展名及重名后缀。
- 验证：原样提取生产 `download_stem` 和 `names_a_path`，在本机独立临时目录实际创建所得文件名。83 个“歌”加 `.mp4`（253 字节）和 62 个“🎵”（252 字节）成功；84 个“歌”（256 字节）和 64 个“🎵”（260 字节）均返回 `ENAMETOOLONG`，尽管没有达到 120 字符阈值。
- 建议：按目标平台的 UTF-8 字节预算安全截断，同时保留扩展名和后缀空间；Windows 另测保留设备名及路径限制。本轮未验证 Windows 文件名行为。

### F22 · P2 · Linux 发布门禁的配置与仓库测试冲突

- 位置：[release.yml:79](../.github/workflows/release.yml#L79)、[packaging.rs:354](../crates/nekonetease/tests/packaging.rs#L354)。
- `test-linux` 为控制构建内存，将 DEV/TEST DEBUG 均设为 `0`；但打包测试强制要求这两项为 `line-tables-only`。测试直接读取仓库 workflow 文件，与本次 shell 的调试信息覆盖无关。
- 验证：实际运行 `cargo test --locked --workspace`，`workspace_test_jobs_keep_line_tables_for_backtraces` 在 packaging.rs:364 断言失败：实际 `Some("0")`，要求 `Some("line-tables-only")`，Cargo 退出码 101。
- 影响：当前 Linux 测试门禁会被确定性阻断，进而阻断依赖它的 quality/publish 流程。配置注释说明直接恢复行号表曾超过 CI 内存预算，不能只改值而忽略资源约束。
- 建议：明确可执行的 CI 内存与回溯诊断策略，再同步 workflow、测试和文档；用真实 CI 验证内存峰值及门禁通过。

## 5. 安全审查及依赖风险

### S01 · 本地 IPC 未验证发送者身份

[single_instance.rs:275](../crates/nekonetease-platform/src/services/platform/single_instance.rs#L275) 用数据路径摘要生成 Linux abstract socket 名称；该命名空间由同一 network namespace 内的用户共享，路径摘要不是认证凭据。accept→read→on_launch 没有 peer UID 校验，当前依赖本身已提供 `peer_creds()`。

代码确认缺少身份校验；在多用户 Linux 环境，知道数据路径的其他本地用户可能发送路径以干扰队列、唤起窗口，或预占名称影响启动。只分析了信任边界，没有做跨 UID 攻击实验，也没有证明远程执行或提权。建议按 P2 加固：Linux 校验 peer UID，或改为权限为 0700 的用户 runtime 目录中的 socket；Windows 独立核验 named pipe ACL。不要把“包含用户名的路径被 hash”当作用户隔离。

Windows named pipe 不支持当前 transport timeout；代码已有 reader 数量上限，但占满读取槽的本地连接仍可长期阻塞后续文件转发。建议在 Windows 真机验证可取消读取，而不只依赖数量上限。

### S02 · 锁定版本存在两项漏洞告警，当前利用路径均有约束

本机未安装 cargo-audit。本轮通过 OSV API 对 Cargo.lock 中 **878 个 registry package/version** 查询，得到 **12 个包版本命中、9 个唯一 advisory**。其中两项是漏洞告警，另外七项仅为停止维护告警。锁文件含平台不活跃版本，不能把全部命中都算作当前二进制漏洞；本地 patch 的 winit/accesskit_unix 也不在 registry 版本扫描范围。

| 依赖 | 告警与修复 | 本项目可达性评估 |
| --- | --- | --- |
| pulldown-cmark 0.13.5 | [RUSTSEC-2026-0433](https://rustsec.org/advisories/RUSTSEC-2026-0433.html)，升级至少 0.13.6 | 嵌套 image wikilink 二次方解析，需 ENABLE_WIKILINKS。已读 Slint 1.16.1 的 styled_text 路径，仅启用 ENABLE_STRIKETHROUGH，未建立当前利用路径；仍应升级以通过依赖门禁并避免后续启用漏洞选项。 |
| zip 9.0.4 | [GHSA-m665-v7pm-7grj](https://github.com/advisories/GHSA-m665-v7pm-7grj)，升级至少 9.0.5 | 告警涉及 ZipArchive 校验与 ZipStreamReader 解压采用不同头信息。项目仅使用 ZipArchive 读取文本和 ZipWriter 导出，不使用 ZipStreamReader、不解压至磁盘；不能据 advisory 标题就声称项目存在 RCE。 |

停止维护告警：bincode 2.0.1、paste 1.0.15、ttf-parser 0.25.1、rustybuzz 0.20.1、zbus_names 3.0.0/4.3.4、zvariant 4.2.0/5.13.1、zvariant_derive 4.2.0/5.13.1。建议通过 Slint、zbus 等上游升级消化，不为消除告警强行做不兼容的全树替换。

构建兼容性补充：本机 Rust 1.99.1 对 vendored winit 的 `cfg_aliases!` 构建脚本产生 `semicolon_in_expressions_from_non_local_macros` 告警，指出未来 Rust 会将其变为硬错误。它不是本次已失败的编译错误，但项目跟随 stable 工具链，应在维护该 fork 或升级上游时消除这项债务。

### 已核对的防护与边界

- 账号 API 使用禁止自动重定向的 client；凭据通过系统 keyring 持久化。本轮未确认 cookie 明文泄露或跨账号污染。
- ZIP 导入使用 enclosed_name 校验，并以实际读取字节累计 64 MiB 解压文本预算，未发现可直接成立的 Zip Slip 磁盘覆盖。
- 诊断导出采用设置白名单和有上限的日志/崩溃尾部，做 home 路径脱敏；没有读取凭据文件。未确认诊断包凭据泄露。
- 发布 Actions 使用 SHA 固定，默认权限只读；AppImage 工具有校验摘要，发布具备签名预检。升级器有签名校验代码，但 [is_available()](../crates/nekonetease-app/src/services/updater/mod.rs#L46) 当前恒为 false，不应把休眠代码的推测风险描述为在线更新攻击面。
- 上述是已检查路径的结果，不构成“全项目无漏洞”的保证。

## 6. UI、动画及软件效能的优化路线

以下区分源码可见的工作量与尚未测量的实际卡顿。没有执行真实显示器、GPU、帧时间、RSS 或音频 underrun 基准；表中的验收指标是建议目标，不是实测值。

| 优先级 | 位置与现状 | 优化方向 | 建议验收 |
| --- | --- | --- | --- |
| 高 | [comments/load.rs:89](../crates/nekonetease-views/src/ui/comments/load.rs#L89)、[social/fetch.rs:258](../crates/nekonetease-views/src/ui/social/fetch.rs#L258)：每页在 UI 线程复制全部已有行、重建去重集合，再 set_vec 全模型重置 | 持久化 ID 集合，分页增量追加，修改用单行通知；避免全量模型失效 | 累计 1 万行时，分页完成的 UI 同步工作尽量控制在 4 ms 内；对比 60/120 Hz 的 p95/p99 帧时间及滚动位置稳定性 |
| 高 | [profile-view.slint:133](../crates/nekonetease-ui/ui/views/social/profile-view.slint#L133)：ScrollView+HorizontalLayout 创建全部歌单卡片，继续加载后持续增长 | 横向列表窗口化，仅创建可见项和缓冲区；保留现有封面请求并发和缓存上限，减少离屏调度及重复绑定 | 100/1000 张歌单下，组件实例和解码图像驻留量受可见窗口及缓存预算约束，区别于随数据量增长的数据模型 |
| 高 | [file_decode.rs:464](../crates/nekonetease-audio/src/player/source/file_decode.rs#L464)：本地解码器直接由音频 callback 拉取，包含磁盘读包和解码 | 在保持 seek/gapless 语义下引入有界预解码；避免实时线程做阻塞 I/O、释放大块内存 | 冷缓存/NAS、扫描并发和设备切换时记录 callback 时长；p99 保留充足音频周期余量，并监测 underrun |
| 高 | [worker/render.rs:199](../crates/nekonetease-video/src/worker/render.rs#L199)：下一帧渲染前对 last 做 Arc::try_unwrap，但 watch 仍强持有它，连续发布时无法回收 buffer；另有 [UI 像素复制](../crates/nekonetease-views/src/ui/mv_player.rs#L253) | 明确归还已替换的旧帧，建立有界回收池，等全部持有者释放后复用；保留暂停、去重和丢帧语义 | 真实 Tokio watch 的所有权模型发 120 帧，119 次回收均失败、引用计数均为 2。960×540 RGBA 若每秒 60 个不同帧，仅新建渲染 buffer 约 124 MB/s；这是条件计算，实际分配率、RSS 和帧时间需再测 |
| 中 | [buffered.rs:140](../crates/nekonetease-audio/src/player/source/buffered.rs#L140)：每 PCM sample Release-store PLAYING，更换 block 时释放旧 Vec | 状态变化时再更新原子值，复用 block 或后台回收 | 44.1 kHz 双声道下避免约 88200 次/秒的重复状态 store；优化前后测量 callback 耗时 |
| 中 | [scan/finish.rs:63](../crates/nekonetease-store/src/database/queries/scan/finish.rs#L63)：任意超过 20 首变化触发全库统计重算 | 累计受影响实体，合并多个目录的维护；先修复 F04 的崩溃一致性 | 10 万首库、多个小目录扫描时，对比总耗时、写锁等待和交互延迟 |
| 中 | [theme.slint:187](../crates/nekonetease-ui/ui/theme.slint#L187)、[view-transition.slint:49](../crates/nekonetease-ui/ui/components/view-transition.slint#L49)：固定 200/250/400 ms；设置仅跳过启动动画 | 统一 reduced motion，接系统偏好并允许用户覆盖；控制页面位移、缩放、面板展开等全部动画 | reduced motion 模式取消大位移；连续快速导航不累积动画；隐藏/最小化窗口确认没有持续动画唤醒 |
| 中 | [messages-view.slint:150](../crates/nekonetease-ui/ui/views/social/messages-view.slint#L150)、[notifications-view.slint:134](../crates/nekonetease-ui/ui/views/social/notifications-view.slint#L134)：重要行只有 TouchArea | 共享可聚焦、带语义的行组件，支持方向键、Enter/Space、可见焦点和选中状态 | 仅用键盘完成会话选择及通知用户跳转；屏幕阅读器读出目标和状态 |
| 中 | [search/apply.rs:144](../crates/nekonetease-views/src/ui/search/apply.rs#L144)：新页请求开始即清空结果 | 保留旧页和滚动位置，显示局部加载状态，成功后替换，失败可重试 | 慢网/错误下不反复空白；旧结果有明确加载提示且不会被当作新页 |

产品能力边界也应清晰表达：私信目前是只读列表，没有发送入口；用户主页的关注/粉丝数没有名单入口；已有云歌单同步主要处理成员和名称，云端重排不会同步。Windows 0.2.0 产物尚未发布，CI 仅 cargo check 全目标，未做链接和运行测试；应用内升级入口也未启用。它们不应全部算作 bug，但应进入后续功能规划，并保持 README、交接文档、设置文案一致。

性能复核可复用现有 [measure-linux-footprint.sh](../scripts/measure-linux-footprint.sh) 和 RSS sampler，在独立测试数据目录中记录 Idle、播放、滚动、频繁切页、扫描并发等场景的 CPU、PSS/USS、GPU 驻留及线程数；同时记录渲染后端、显示刷新率、库大小和冷/热缓存条件。项目的 [ADR 34](adr/0034-performance-is-profiled-not-benchmarked.md) 已明确依赖真实工作负载 profiling、没有 CI 性能门禁，后续优化应保留前后可比较的采样记录。

## 7. 验证记录和整改顺序

资源约束：本轮命令和子代理的验证均设置 `taskset -c 0-3`；Cargo 构建并发先 2 后 4，Rust 测试并发 4，Rayon/OMP 上限 4。约束的是审计进程可运行的四个逻辑 CPU，不是把应用自身永久改为只有四个 OS 线程。测试产物和独立 ALSA null 配置放在仓库外；测试 D-Bus 指向不可用的独立地址，避免后端初始化访问当前桌面的凭据服务或注册 MPRIS。没有覆盖用户音频设置或媒体库。

| 验证 | 结果 |
| --- | --- |
| cargo fmt --all --check | 通过，退出码 0 |
| python3 scripts/test_prepare_release.py | 5 项通过，退出码 0 |
| cargo test --locked --workspace --no-fail-fast | 最终退出码 101：52 个测试目标，3959 通过、1 失败、0 忽略；唯一失败为 F22。首轮完整收集曾有 3 个 ALSA 失败，原因是本轮隔离配置遗漏 pcm.null；补齐配置后已复跑完整工作区，三个失败均消失 |
| cargo clippy --locked --workspace --all-targets -- -D warnings | 通过，退出码 0；vendored winit 的未来兼容性告警另见 S02 |
| OSV 锁文件查询及人工可达性分析 | 878 包版本，12 命中、9 唯一告警；两项漏洞告警、七项停止维护告警 |
| SQLite 真实 migrations/trigger 复现 | 确认 F04 数据库统计失真 |
| Rust 真实分批/编码函数探针 | 确认 F19 空选择零批、F20 大选择分两批；队列覆盖由调用链静态确认 |
| 音频结束时序模型 | 固定交错后返回 Ended，但队列仍有 16384 个 sample；非真实播放集成测试 |
| 生产 RangeReader + 本机 HTTP 探针 | 完整响应读满 180000 字节；短响应仅复制 4096 字节便成功结束，确认 F07 |
| 同步纯算法探针 | 执行生产算法，确认 F10 的快照空计划和随后误加回曲目 |
| Unicode 下载名及真实文件创建 | 执行生产名称清理函数，确认 F21；两个正常长度对照成功，两个超长名称返回 ENAMETOOLONG |
| MV 帧回收所有权模型 | 使用真实 Tokio watch，复现生产发布/回收顺序；120 帧中 119 次 Arc 回收尝试均失败。未执行真实渲染或帧时间基准 |

本机原始证据位于仓库外的 `~/.cache/nekonetease-audit/`：`test.log`、`test-all.log`、`playback-retest.log`、`test-final.log`、`clippy.log`、`osv-results.json`、`osv-details.json`，以及 `probes/` 下的 Rust/SQLite 探针源码和输出。探针不是已加入项目的正式回归测试；报告正文保留了关键输入、实际结果及验证范围，避免将时序模型或函数抽取误称为端到端测试。

本轮未执行真实账号登录/远端写操作、Windows/WASAPI 测试、真实视频销毁压力测试、GUI 自动化、GPU 或大库性能基准。网络及 UI 的相关结论以代码路径为依据；未确认的攻击和性能影响已单独说明。

建议按以下顺序整改，每批都增加能触发实际缺陷的行为测试：

1. 修复 F01 的句柄寿命，以及 F02 的队列结束判断；同时升级 S02 的两个可修复版本，解决 F22 的确定性发布门禁失败。
2. 修复 F03/F04/F05/F10，先保证扫描恢复、位置保存和同步基线不损坏用户状态。
3. 修复 F06/F07/F08/F09，把离线入口、完整下载校验、下载背压和写后缓存一致性作为一个验收单元。
4. 修复 F11–F18 的请求代次、草稿生命周期、分页和重试；补齐 F19/F20 的跨进程场景，处理 F21 的 Unicode 文件名。
5. 为 S01 增加用户身份边界；建立 Windows 链接/运行门禁；在正确性稳定后，依照第 6 节采样帧时间、主线程工作和音频实时预算，再实施性能及动画优化。

测试改进应优先覆盖编排层：源码字符串断言或底层 helper 测试不能证明“断网缓存可播放”“二次启动能 raise”“多个 IPC 分片保留全部文件”“旧请求不会修改新页面”。上述已确认问题正是现有检查与真实入口之间的缺口。

## 8. 授权整改记录

以下为后续实施记录，上述基线测试数字不能作为整改后的通过证明。统一验证使用独立 target 目录、ALSA null 设备和不可达的测试 D-Bus 地址；所有本轮构建命令及子进程限制在 CPU 0–3，Cargo/test/Rayon/OMP 并发不超过 4。

| 原始发现 | 当前实现 |
| --- | --- |
| F01/F02 | 唤醒锁覆盖完整 mpv_wakeup 调用；音频 EOF 由已排空且断开的通道决定，移除逐采样的重复状态写入。 |
| F03/F04/F05 | 空目录也完成清理；bulk 事务持久化统计重建债务、启动及后续扫描恢复；周期及退出仅持久化本地曲目播放位置。 |
| F06/F07/F08 | 账号隔离的完整缓存及有界元数据可在 API 请求前播放；短 Range 响应继续读取并核对最终总长；音频后台缓存最多 2 个实际工作任务、去重且无等待队列。 |
| F09/F10 | 歌单成功写操作使详情缓存失效，并阻止旧在途读取回填；成员相同但快照变化时仍推进同步基线。 |
| F11/F12/F17/F18 | 评论发送使用独立令牌，切换资源完整重置草稿/回复/忙状态；点赞回滚核对操作代次；楼层使用服务端 i64 游标分页、去重和重试。 |
| F13/F14/F15/F16 | 歌单异步回调核对资源、详情及账号代次；选择器读取全部原始分页且显式报告失败；会话列表有独立重试入口。 |
| F19/F20/S01 | 一次启动的多帧在一个连接内聚合后仅回调一次；空启动显式发送；限制单帧/聚合大小、帧数及连接总期限；Unix 双向验证 peer euid。Windows 补有界连接及非阻塞管道就绪检测，ACL 隔离尚未验收。 |
| F21/F22/S02 | MV 下载标题同时限制 UTF-8 字节数和字符数；发布测试区分 Linux 内存预算与 Windows 调试策略；锁文件升级 pulldown-cmark 至 0.13.6、zip 至 9.3.0。 |

MV 页面的交互与效能调整包括：单击播放/暂停、双击全屏的冲突处理，切换资源时取消延迟点击；暂停时保留控制栏、键盘操作唤醒控制栏、F11 全屏；播放错误及可重试入口、画质切换加载反馈；缩小窗口时保留关键操作且隐藏控制栏不再命中画质按钮。帧回收使用真实 watch 替换后的 Arc，仅复用无读者的分配；reset/shutdown 与发布校验使用同一锁，过期渲染不能恢复已关闭的画面。打开失败日志不再记录可能带签名凭据的流 URL。后台 MV 缓存最多 1 个实际任务，关闭、换来源、账号切换及退出请求取消，取消检查覆盖读取前后及原子提交前；显式下载使用独立单任务名额，重复点击不产生排队任务。

MV 交互交叉审查另外修正了两处框架事件问题：普通指针移动使用 pointer-event 唤醒控制栏，不再依赖仅拖动时触发的 moved；进入全屏覆盖层时恢复快捷键焦点，防止隐藏的评论输入框继续接收播放按键。播放器独立记录调用方的播放意图，关闭立即退休待解析请求并阻挡迟到的活动状态；同 MV 重播也会退休旧清晰度请求。Playing/Paused 自行清除旧错误并刷新标题，避免 watch 合并 Loading 通知后仍显示上次失败；音量提示补齐全部 16 种语言。打开“正在播放”页或缩入迷你窗口时，以同一显示条件挂载视频覆盖层并恢复快捷键焦点，避免内嵌画面已卸载却只剩声音；相似 MV 切换通过资源 ID 恢复焦点。极矮覆盖层缩减上下控制栏高度，保留关闭与播放入口。

离线缓存的总预算同时统计媒体和有效 manifest；淘汰最后一种格式时连带删除元数据，并准确计入实际释放字节。新增真实文件测试覆盖恰好满预算、超出 1 字节的淘汰、TTL 清理及多格式共享元数据。

搜索翻页保留当前成功页，请求失败后 Retry 请求原页、下一页导航不跳页；新关键词或分类完整失效旧缓存。Social 分页增量追加，避免重建已有行；个人页横向歌单仅实例化可见区及缓冲卡片，保留完整滚动尺寸。

最终验证针对全部整改后的代码执行，结果如下；第 7 节保留的是整改前基线。

| 验证 | 最终结果 |
| --- | --- |
| `cargo test --locked --workspace --tests --no-fail-fast` | 退出码 0；52 个测试目标，4037 项通过、0 失败、0 忽略。排除 IPC 子进程两条带过滤项的重复汇总。 |
| `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` | 退出码 0；vendored winit 构建脚本仍有 S02 所列的未来兼容性告警。 |
| `cargo fmt --all --check`、`git diff --check` | 均退出码 0。 |
| `python3 scripts/test_prepare_release.py` | 5 项通过，退出码 0。 |
| 全部翻译目录 `msgfmt --check` | 16 种语言全部通过。 |

Rust 验证统一使用 `taskset -c 0-3`，`CARGO_BUILD_JOBS=4`、`RUST_TEST_THREADS=4`、`RAYON_NUM_THREADS=4`、`OMP_NUM_THREADS=4`，DEV/TEST DEBUG 均为 `0`；target、ALSA null 配置及不可达的测试 D-Bus 地址沿用本节开头所述的独立环境。最终日志保存在 `~/.cache/nekonetease-audit/workspace-tests-verified.log` 和 `clippy-verified.log`。F01 的新增生命周期测试在原实现确定性失败；F04 的真实统计恢复测试在修复后通过。上述测试包含视频帧复用、过期帧拒绝及缓存取消等回归，不包含真实 Slint 点击、拖动和焦点切换的端到端验收。

仍需独立环境验收：真实显示器上的 MV 点击/拖动/全屏、窄窗口及低高度详情页控制栏布局、长翻译观感，GPU 帧时间与大型媒体库性能，Windows named pipe ACL 和运行行为，sanitizer 视频销毁压力测试。Slint/模型几何检查不能替代这些验收；未执行真实账号写入或改动用户媒体库。

MV 缓存取消为协作式取消：已进入阻塞网络读取的任务可能要等待最长 60 秒的读取超时；RangeReader 的 200 fallback spool 也不能即时终止。实际工作任务持续持有并发名额，因此关闭或切换期间不会因取消等待而无界新增下载。Close 后立即重播与旧回调交错，以及高帧率和反复分辨率切换，仍需真实 UI 与视频压力场景验收。
