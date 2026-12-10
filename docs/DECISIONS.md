# 决策记录

只记"改了会后悔"或"不写下来以后会重复踩"的决定。小修（typo、格式、局部重构、调试）不记。

格式：每条包含 日期 / 结论 / 背景 / 代价 / 未做。

---

## 2026-12-02 `/filess/digest` 用 structHash + hash 两路指纹

**结论**：`hash` = 路径 + mtime + size + 类型（内容指纹）；`structHash` = 路径 + isDir + invalid（结构指纹）。两路独立累加，各自与遍历顺序无关。

**背景**：用户指出"删除和变更分不开"，随后自己提出"删除和修改计算的指纹分开不就行了"。单一聚合指纹无法区分这两类变化。

**判定规则**（已写进 README，客户端照此判断）：
- `hash` 相同 ⇒ 没有任何变化，不必看 structHash
- `structHash` 相同 + `hash` 不同 ⇒ 纯修改（改内容/改 mtime/改大小）
- `structHash` 不同 + `count` 减少 ⇒ 有删除
- `structHash` 不同 + `count` 增加 ⇒ 有新增
- `structHash` 不同 + `count` 不变 ⇒ 改名，或增删数量正好抵消

**已知局限**：方向（增/删）不在指纹里，只在 `count` 增减里；"删了几个"拿不到。新增/修改本来不需要 structHash，它唯一不可替代的价值是 `count` 抵消时仍能发现集合变了。

**代价**：每百万条目多约 9ms（Windows 本机合成基准 28ms → 37ms，+33%）。实测 22 条的目录 `elapsedMs` 约 0.02ms。

**未做**：服务端事件流水（可精确回答"删了哪个"）——用户明确表示"这个不用"。

---

## 2026-12-02 根目录必须挂在非 `/` 的挂载点上

**结论**：`main/file_watcher.go` 的 `isMountReady()` 沿祖先链查 `/proc/mounts`，若一路退到 `/` 才匹配，判定"根本没挂载"，根目录永不扫描。这是刻意设计（NAS 未挂载时不扫、等挂载后再扫），但没有配置开关可以绕过。

**背景**：VMware Debian 测试机上整盘都在 `/` 文件系统里，`go.yaml` 的 roots 全被 `WARN 根目录未挂载，后台等待挂载` 挂起，所有查询接口返回 `404 路径未被索引`。用 `mount --bind /opt/sfs-test /mnt/sfs` 造出挂载点后恢复正常。

**部署注意**：根目录所在的挂载点必须是独立挂载（LVM、NFS、SMB、bind mount 都行）；单盘非分区部署必须自己造一个。

**未做**：没有加"跳过挂载检测"的配置项。要加就加一个 `skipMountCheck: true`，但会让"未挂载时不要扫描空目录"的保护失效。

---

## 2026-12-02 停服务后再删 `index.db`

**结论**：进程收到信号后会写快照，`pkill` 之后立刻 `rm -f index.db` 可能被退出前写回，下一次启动就会加载到旧状态。

**背景**：测试脚本里 `pkill → sleep 1 → rm index.db → start`，结果新进程加载了上一个实例的快照，索引比磁盘少 3 个文件。改成 `等进程真的退出（轮询 pgrep）→ 再删` 后 22/22 完全一致。

---

## 2026-12-02 扫描收尾必须重建一次父子关系

**结论**：`main/file_watcher.go` 的 `setupWatches` 用 4 个 worker 并发消费 `scanChan`，子项可能先于父目录入库；`Upsert`/`UpsertDir` 里 `parentID := PathMap[pKey]` 查不到父级就得到 0，节点被挂到 0 号父级上，**索引里存在、列表和指纹里永远看不到**。修法：`watchWg.Wait()` 之后调用一次 `repairParentLinks()`（按路径重算 ParentID 并重建 TreeMap/ChildTreeMap）。WAL 重放结束时（`onReplayDone`）也调一次，兜住历史索引里已经存在的孤儿。

**背景**：VM 冷启动 3 轮实测，索引条数与磁盘条目一致（30=30、索引 31 含重复根目录），`/list root1` 却返回 0 条或 5 条。加 `repairParentLinks()` 后同场景 3 轮全对（22/6），日志出现 `扫描收尾修复了父子关系 修正节点数:19`、`修正节点数:9` —— 证明竞态真实存在且修复生效。

**代价**：O(N) 一遍路径哈希 + 两次 map 重建；22 条约 0.1ms，可忽略。幂等，父子关系本来就对时只重算不改。

**未做**：没有改成"扫描结果按父路径分批串行入库"（能根治竞态但会让冷启动变慢），选择了事后修复这条更低风险的路径。

---

## 2026-12-02 目录 mtime 一律以 stat 为准，目录 Size 不进指纹

**结论**：`UpsertDir` 内部对目录 `os.Stat` 取真实 mtime，忽略调用方传入的时间（事件路径传的是 `time.Now()`，即"发现时刻"）。`/filess/digest` 里目录的 `size` 按 0 计入（`digestSize()`），因为目录 Size 是"子树字节累计值"这一派生字段，重放/重建后可能合法地发生变化。

**背景**：同一棵树冷启动两轮，`structHash` 与 `count` 完全一致但 `hash` 每轮都变（`2eb386…`/`c5c982…`/`3c2157…`）。原因是同一个目录节点在扫描路径拿到真实 mtime、在事件路径拿到 `time.Now()`，谁最后写谁生效。目录 Size 漂移则是 WAL 重放时 `UpsertParentSize` 的加减与在线路径不对称造成的（`dirB` 出现过 `-8`）。两处都修完后 3 轮冷启动 `hash=c5c982…` 完全一致，`dirA` 索引 Size 101 == `du -sb` 101。

**代价**：每个目录多一次 `os.Stat`；`UpsertDir` 元数据未变时提前返回，顺带省掉一次 WAL 写。

**未做**：没有给 `/filess/digest` 加"是否包含目录自身 mtime"的开关；目录自身的 mtime 变化（如 `touch dir`）仍会被算作内容变化，这是想要的语义。

---

## 2026-12-02 `IN_ATTRIB` 改为配置项，默认关闭

**结论**：`watchMask` 由 `buildWatchMask(selfConfig.WatchAttrib)` 生成，`watchAttrib` 默认 `false`。打开时掩码 `1996`，关闭时 `1992`（差值就是 `IN_ATTRIB=0x4`），启动日志会打印实际掩码。

**背景**：为覆盖"只调 `utimensat`"的工具（`rsync -t`、`tar` 解包回写时间、`python os.utime`）我把 `IN_ATTRIB` 加进了监听掩码，用户指出"会导致事件暴增"。实测（Debian 13 / kernel 6.12 / ext4，500 文件）：`chmod` 500 事件 / 真实变更 0；`utimensat` 500 / 500；`touch` 500 / 0（另有 `IN_CLOSE_WRITE`）；`rm` **0**——`unlink` 并不产生 `IN_ATTRIB`，我原来代码注释里那句"unlink 时会先触发一次"是错的，已改。

**代价与判断**：`IN_ATTRIB` 是纯放大器，每个事件都要 `stat` + 抢 `mu` 才能判定"其实没变"。16384 的队列上限意味着一次 10 万文件的 `chmod -R` 必然溢出并触发全量对账。而它能发现的场景（只改时间戳）在用户自己的排序里就是"窄"。两头一称，默认关、需要的人开更合算。

**未做**：没有做 attrib 事件的去抖/合批（攒 100ms 再统一 stat）。真要开 `watchAttrib` 且有 `chmod -R` 类负载，这是下一步该做的事。

---

## 2026-12-02 `/filess/changed` 用 `(mtime,id)` 游标翻页，不用 offset

**结论**：请求加 `beforeModTime` + `beforeId`，响应回 `hasMore` + `nextModTime` + `nextId`；堆的比较键从「只看 `ModTime`」改成「`(ModTime, ID)` 全序」，容量 `limit+1` 当哨兵判断 `hasMore`。

**背景**：原来 `limit` 上限 1000 且没有 `offset`，超过 1000 条明细的窗口只能靠客户端自己切时间窗。加 `offset` 看着更对称，但 `/changed` 的结果是「按 mtime 出堆」的，同一秒内多条在堆里顺序不定——同一个 `offset` 两次请求可能返回不同集合，会漏也会重。

**代价**：堆从 `limit` 变 `limit+1`（一条），排序 O(n log n) 不变，内存不变；多了一个必须客户端正确回传的游标。`count` 语义保持「窗口内完整命中数」，不受游标影响。

**未做**：没有做「正序翻页」（从最早往最新）。`/changed` 的用途是"最近改了什么"，从新到旧够用；真要正序得另加一个方向字段。

---

## 2026-12-02 重命名必须保留纳秒 mtime，WAL 重放补一次 stat

**结论**：`RenameNode` 增加 `mtimeNs` 参数（调用方传 `info.ModTime().UnixNano()`）；`RenameNodeRebuild` 重放时对 `newPath` 补一次 `os.Stat` 拿回纳秒，失败才退回 `秒*1e9`。

**背景**：这两处原本写的是 `node.ModTimeNs = time * 1000000000`（`time` 是秒），等于把纳秒**抹成 0**。实测链：`mkdir mvd + 5 文件 → mv mvd mvd2 → mv 出去 → mv 回来`，回到同名路径后 digest 的 `hash` 从 `dfc23693` 变成 `b1df3f27`（内容一字未改），因为 mv 过的节点退回了秒级精度。连带后果是 mv 过的文件失去"同秒等大小改写"的检测能力。

**代价**：WAL 的 `OpRename` 记录不必改格式（仍只存秒），代价是重放时每次 rename 多一次 `os.Stat`。之所以敢在重放里 stat 磁盘：重放发生在启动时，磁盘已是最终态，且后续 OpUpdate 会按顺序覆盖成更新的值。

**未做**：没有把纳秒写进 WAL。真要做到"重放完全不依赖磁盘"，得再升一次索引版本并改 `OpRename` 记录格式；目前不值得，因为 stat 的失败分支只是退回秒级，不会错乱。

---

## 2026-12-03 WAL 超阈值时写增量快照，而不是重写全量

**结论**：新增 `main/file_delta.go`。checkpoint 时只把"脏节点"（自上次落盘以来增删改过的节点）写成 `index.db.N.delta`，不再整份重写 `index.db`；delta 文件数超过 8 个、或总量超过基线 1/4、或单次脏节点超过总节点一半时才合并成新基线。

**背景**：线上日志给出病根——`StringStore 100.3MB`（约 100 万节点）、`WAL 85.7MB ≈ 103 万条`、阈值 100MB，**checkpoint 从未执行过**。因为一次 checkpoint 要重写 130MB，太贵，所以阈值被设得很高，于是 WAL 无限堆积，每次重启要重放上百万条（实测启动 4–6 秒）。这是一个自我强化的恶性循环：快照越贵 → 阈值越高 → WAL 越厚 → 重放越慢。

**代价**：多一套 delta 文件格式与合并逻辑（约 400 行）；`SetNode` / `DeleteNodeFromMap` 成为唯一的节点写入入口，任何绕过它们的改动都会漏标脏。实测 22 条目的树：SIGTERM 落盘 450 字节 vs 基线 2243 字节，重启 `已应用增量快照 份数=1` 后数据与磁盘完全一致。

**未做**：没有做"按目录分片的 delta"。单个 delta 仍是全量扫描脏集合，脏节点上百万时写一份仍要几秒；真要再快得按子树切分并把清理逻辑改成区间判断。

---

## 2026-12-03 N-gram 索引后台异步构建，构建期间 /search 返回 503

**结论**：`buildNgramIndexAsync()` 在 `Start()` 末尾起协程分批构建倒排索引（每批 4096 个节点，批内持读锁取名字、锁外写索引，批间 `runtime.Gosched()`）；构建完成前 `/search` 返回 503，`/changed`、`/list`、`/digest` 不受影响。

**背景**：实测 `generateNgrams` 是 O(n²) 子串爆炸（15 字符的名字约 120 个 gram），20 万典型文件名测出 **19.6 μs/节点**，100 万节点约 20 秒——这才是启动慢的真瓶颈，不是读盘。把这 20 秒从启动关键路径上摘出去，服务能立刻对外提供除搜索以外的全部能力。

**代价**：启动后有一段时间搜索不可用（返回 503 而不是空结果）；构建期间发生的删除要记进 `pendingRemovals`，构建结束后补删，否则会留下幽灵条目（已实测 `补删` 计数为 0 的正常路径）。

**未做**：`MaxGram` 没有从 10 降到 3。实测降到 3 只能省 28% 的 gram 数量，但会让长关键词的候选集变大；当前瓶颈是构建期的一次性成本，降 MaxGram 是永久性语义妥协，不划算。

---

## 2026-12-03 增量合并阈值做成配置项，判据用 `>=` 而不是 `>`

**结论**：`maxDeltaFiles`（默认 8）与 `deltaMergeRatio`（默认 4）进 `go.yaml`，启动日志打印实际生效值；`maxDeltaFiles` 的判据是「已有 delta 数 `>=` 上限就合并」，语义是"磁盘上最多同时存在 N 个 delta"。

**背景**：合并一次要重写全量基线，成本随节点数线性增长，不能写死。原来用 `len(seqs) > maxDeltaFiles`，设成 2 时实测会留住 3 个 delta（1、2、3 才合并），和"上限 2"的直觉差一档。改成 `>=` 后实测序列是 `1 → 2 → 合并归零 → 1 → 2`，峰值正好等于配置值。

**代价**：多两个配置项和一次启动日志；配置项写 0 或负数时回退默认值（`maxDeltaFilesLimit()` / `deltaMergeRatioLimit()` 内部兜底）。注意 `deltaMergeRatio` 是分母：调**大**更容易合并（1/8 比 1/4 小），这个方向容易记反。

**未做**：没有做运行时热更新（改 yaml 要重启）。

---

## 2026-12-03 基线不存在时丢弃残留 delta，否则会静默产生残缺索引

**结论**：`Start()` 在 `LoadSnapshot` 之前检查基线文件，不存在就 `removeAllDeltas()` 并打 `WARN 基线不存在但存在残留增量文件，已丢弃并全量重扫`。

**背景**：delta 记的是"相对基线的差异"，没有基线就无从应用。`LoadSnapshot` 对文件不存在返回 `nil`（正常状态，不打错误），于是残留 delta 被应用到空索引上，得到几个孤立节点；`len(Nodes) > 0` 又让它走进"热启动"分支、跳过全量扫描。实测表现：磁盘 26 个文件，`digest` 只报 `count=2`，服务不报任何错误。触发场景很朴素——手工 `rm index.db` 想强制重扫。

**代价**：启动时多一次 `os.Stat` 和一次目录列举；极端情况下（真正的基线文件被外部删除）会丢掉一批本可应用的增量，代价是重扫一次，可接受。

**未做**：没有在 `LoadSnapshot` 内部处理，因为该函数也被别处调用语义上只负责"读文件"。也没有守护 `index.db` 被并发删除的情况（那种情况和崩溃等价，靠 WAL 兜）。

---

## 2026-12-03 删除历史落独立 SQLite 库，按「roots 下第一层」分组 debounce

**结论**：新增 `main/file_history.go` + `deleted.db`（`ncruces/go-sqlite3`，纯 Go 免 CGO）。`Remove` 家族拆成 `Remove` / `RemoveMovedOut` / `RemoveReconciled`，只有最外层节点记一条；写入按组 debounce（组键 = 路径所属 root 之后的第一段），静默 3 秒落库，单组最长压制 30 秒、全局待落库上限 20 万条。

**背景**：索引里删掉的节点不留任何痕迹，`/filess/changed` 看不见删除、`/digest` 只能告诉你"变了"、`/list` 只能靠前后两次全量 diff。用户的原始诉求是"服务端记录删除明细"，且明确指出**对接端不确定什么时候来拉**——所以记录必须持久，内存环形缓冲不够，这就是选 SQLite 而不是内存队列的原因。用户还明确两条约束：「只记删除」（改名不算）和「如果删除目录，只记录目录」。

**为什么不逐条写**：`rm -rf dirA` 会派发十万条 `IN_DELETE`，而且内核是**子先父后**——收到文件删除时还不知道父目录马上要被删。逐条写库等于先写十万条再删掉。延迟到静默后，父目录已从 `PathMap` 消失，`filterHistoryRows` 的"父目录不在了就丢"一道就能滤掉子项，实测 `rm -rf` 十文件目录只留 1 条。

**为什么按第一层分组**：全局单计时器会让 `dirB` 的单文件删除被 `dirA` 的删除风暴反复拖住；按父目录分组又会把一棵树切成几十组、各自提前落库，子项记录重新冒出来。取 root 之后第一段是两者的平衡点。

**目录 size 为什么要补**：目录 Size 是子树字节累计值，`rm -rf` 时子文件逐个被删、每删一个就从父目录 Size 里扣掉，等到目录自己被删，Size 已经是 0。`noteDirShrink` 在每次扣减前把扣掉的量记进 `dirShrink[parentID]`（5 分钟过期），目录落库时加回去。实测 10 文件目录删除前索引 size=211，记录里也是 211。

**代价**：`rm` 之后最多 3 秒才能查到（对接端定时轮询无感，删完立刻查要等）；窗口内崩溃会丢这批内存记录；依赖新增约 11MB 二进制体积（33.4MB → 44.6MB）；`go get` 顺带把 go 指令升到 1.26.0、`x/sys` 等依赖升了一轮。

**未做**：跨文件系统 `mv` 记成 `deleted`（内核在这种场景下做的是复制+删除，本来就没有 MOVED 事件，无法区分）；没有做 `moved`（命中目标位置的移动）记录，用户明确只要删除；没有做进程崩溃后的"未落库记录恢复"。

**后续（2026-12-03）**：用户要求「加个配置项，默认关闭，开启才记录到 sqlite，不然不记录」。已加 `historyEnabled`（默认 `false`）：关闭时完全不打开库、`removeWithReason` 里连 `historyRow` 的构造都跳过（`historyOn` 原子布尔短路），`/history` 返回 503；已存在的 `deleted.db` 保留不删，重新打开即可查到旧数据。实测 12/12：关闭态不生成库文件、删文件后仍无库、打开后正常记录、再关闭不写入但旧数据仍可查、主链路回归 31/31。

---

## 2026-12-04 卸载后索引冻结不清空；恢复按 st_dev 分「补 watch」和「清空重扫」

**结论**：磁盘被卸载时索引**不清节点**，只把该 root 标记为不可用；恢复时按挂载点 `st_dev` 分两档——同盘只重建 watch（不读盘），换盘则清空该 root 再全量重扫。

**背景**：用户问"未挂载的磁盘有跳过吗"，顺带问到卸载时该不该清节点。我一开始答"应该清"，用户追问"为什么"，重新权衡后发现清是错的。

**为什么不清**：① 清空后重新挂载走全量重扫，十万文件几十秒到几分钟，这段时间所有查询返回空；② 对接端若按 `/list` 做删除同步，卸载瞬间会把它整份备份删掉；③ 卸载不等于删除，文件还在盘上，把"此刻不可见"写成数据事实是错的。

**为什么要重建 watch**：`umount` 时内核给该盘上每个 watch 发 `IN_UNMOUNT` + `IN_IGNORED`，watch 被摘掉，`mount` 回来不会自动恢复。哪怕内容一个字节没变，此后该 root 下所有增删改都收不到，索引从"实时"退化成快照。而重建 watch 不需要读盘——索引里有目录路径，遍历重挂即可，成本是目录数量级。

**为什么看 `st_dev`**：挂回来的可能不是同一块盘。此时索引里每个路径都指向新盘上不存在的文件，只重建 watch 会让假索引继续被实时更新。换盘后 `st_dev` 必变，同盘重挂则不变。

**关键实现点（踩过）**：`recoverWatches` 必须先 `DeleteWd` 清掉旧映射。内核已作废的 wd 若留在 `PathToWd`，`addWatch` 看到记录就 `return`，watch 永远补不回来——这是"看起来做了恢复、实际没恢复"的陷阱。

**关键实现点（第二次踩）**：收到 `IN_UNMOUNT` 就标记不可用，**不看当前 `isMountReady`**。`umount && mount` 若在几十毫秒内跑完，处理事件时盘已经回来，按当前状态判断会得出"一切正常"，而 `watchMounts` 30 秒采样也看不到中间态——这条路径就是"索引静默停更"。

**代价**：`watchMounts` 每 30 秒 stat 一次每个 root（可忽略）；换盘时会写一批 `OpDelete` WAL。

**未做**：卸载期间磁盘上被删的文件仍是幽灵条目（重扫只 Upsert 不 diff，要等重启重建快照）；没有配置项关闭挂载检测。

**验证**（VM，真实文件系统 loop+ext4，`mount1.sh` 14/14；主链路回归 `run2.sh` 31/31）：卸载后日志出现「已卸载」且条目冻结在 23；同盘挂回走「仅重建监听（未读盘）」且条目仍是 23；之后新建文件立刻可见（watch 真的接回来了）；`umount && mount` 连跑也被恢复；换 tmpfs 挂同一路径时识别为「设备号变了（换盘）」并清空重扫，索引里只剩新盘内容。

**后续（2026-12-04 晚）：删掉 `waitForMountAndScan`，恢复只留一个状态机**

用户指出「加 purge 跟 rootReady 作用冲突」。确实：启动时未挂载的 root 原来会额外起一个 10 秒轮询协程（`waitForMountAndScan`），而 `watchMounts` 也在观察同一个 root；盘挂回来时两者都会醒，一个全量扫、一个按索引重建 watch，谁先谁后看调度。

**结论**：删除 `waitForMountAndScan` 及两处 `go` 调用；启动时未挂载的 root 只往 `rootReady` 里写 `false`，恢复完全由采样器走同一个「未就绪 → 就绪」分支。

**新增 `roots.dev`**：把每个 root 索引所描述的设备号（`st_dev`）落盘成与 `index.db` 同目录的小 JSON。没有它时，启动时未挂载的 root 只能二选一——盲信快照（换盘留下幽灵条目）或每次开机全量重扫（automount 场景丢掉热启动收益）。现在三种情况都能判：同盘 → 只补 watch；换盘 → 清空重扫；无记录（首次运行 / 文件被删）→ 保守清空重扫。`roots.dev` 损坏或读不到按首次运行处理，不阻断启动。

**代价**：多一个小文件与四次全量写；无记录时仍要重扫一次。

**验证**（`mount2.sh`，`mountCheckInterval: 5`）：阶段 0 正常启动后 `roots.dev` = `{"/mnt/sfs/root1":1792,"/mnt/sfs/root2":1792}`；A 未挂载启动→挂同盘，走「仅重建监听」，条目 22 保留、新建文件后 23；B 未挂载启动→挂另一块盘，日志「原因:换盘 旧设备:1792」，清空重扫后 count=1 与磁盘一致；C 删掉 `roots.dev` 后同场景，日志「原因:无历史设备号」保守重扫，count=23 与磁盘（21 索引 + 2 目录，`ignore.log` 被 excludeSuffix 排除）一致，且 `roots.dev` 被重建。主链路回归 31/31。

**后续二次（2026-12-04 晚）：`st_dev` 单独用不可靠，改成四项证据**

用户问「磁盘设备号不会变吗」，答：会。`st_dev` 只在「同一设备节点 + 同一次开机」下稳定，破掉前提的情况包括 loop/dm 重新枚举、USB 枚举顺序变化、跨重启换盘恰好占同一个设备号，以及最要命的 **NFS/CIFS 每次重新挂载都重新分配匿名设备号**——只看设备号时，网络盘每次重挂都被判成换盘，全量重扫。

**结论**：`roots.dev` 从 `map[root]uint64` 升级为 `map[root]rootIdentity`，记 `dev`、`fstype`、`source`（`/proc/mounts` 第一列）、`blocks`（`statfs` 总字节）。判定顺序：

1. `source` 两边都非空且不同 → 不同的盘（挡住"换盘但设备号撞车"）
2. `dev` 相同 → 同一块盘（本地盘零成本路径）
3. `fstype` + `source` 相同，且 `blocks` 相同或任一方为 0 → 同一块盘（网络盘重挂靠这条）
4. 其余 → 换盘

**代价**：每轮采样多一次 `statfs` 与一次 `/proc/mounts` 解析（每 root 两行，量级可忽略）；`roots.dev` 旧格式自动迁移。

**已知弱点**：同类型、同挂载源、同大小的两个不同实例（如两次 `mount -t tmpfs -o size=64m tmpfs`）会被认成同一块盘。对备份目标不构成现实问题，记录在案。

**验证**：`sameDisk` 逻辑逐字复制成独立程序跑 11 个用例全过（含 NFS 重挂、换导出、跨重启换盘撞号、旧格式、空记录、块数缺失）；VM `mount2.sh` 三场景仍全绿，`roots.dev` 实际内容为 `{"dev":1792,"fstype":"ext4","source":"/dev/loop0","blocks":57381888}`；主链路回归 31/31。

---

## 2026-12-07 日志写入加 256KB / 1 秒缓冲

**结论**：`logger/dailyRotateWriter` 内部用 `bufio.Writer`（256KB）包住 `lumberjack.Logger`，写满或距上次落盘超过 1 秒才发生一次 `write` 系统调用。

**背景**：用户问「zap 没有对量大时候的优化吗」。zap 的三层优化里我们只用到了"不分配"（`buffer.Buffer` 池化）和"不该编码"（`CheckedEntry` 先判级别），第三层"不急着落盘"没接——每条日志一次 syscall。实测整条 `Write` 2700ns，其中跨天判断只有 6–12ns，瓶颈全在 syscall。

**为什么自己写 bufio 而不是用 `zapcore.BufferedWriteSyncer`**：`BufferedWriteSyncer` 接在 WriteSyncer 层，缓冲区里的字节要在 flush 时才决定写进哪个文件；跨零点的那一刻，前一天最后几条会被刷进新一天的文件（日期错了）。把缓冲放在 `dailyRotateWriter` 内部，`rotateLocked` 切文件前先 `w.buffer.Flush()`，日期归属就永远正确。

**代价**：崩溃（`kill -9`、断电）时最多丢 1 秒内的日志；优雅退出走 `cleanup()` → `zl.Sync()` → `Close()`，不丢。1 秒是有意选的——zap 默认 30 秒，排障时丢半分钟通常正是最想看的那半分钟。

**同步语义变更**：`Sync()` 从 no-op 变成真实刷盘，`Close()` 先刷缓冲再关文件；跨天滚动、`MaxSize` 滚动（lumberjack 内部）都发生在缓冲之下，不需要额外处理。

**实测**（Windows 本机，16 线程，400k×2）：
- `Write`（带缓冲）：2700ns → **81–84ns**，吞吐 22 MB/s → **1100+ MB/s**
- 对照：不经缓冲直接写 lumberjack 的版本反而掉到 5000ns+（大量小写入把磁盘调度打散）
- 完整 zap 路径（编码 + core + 缓冲写入）3.2–5.8µs，编码仍是主要成本

**未做**：`zapcore.NewSamplerWithOptions` 限流（会丢日志，错误风暴场景才需要）；异步 core（多一个 goroutine 和队列，收益不如缓冲直接）。

**后续（同日，VM 实测发现漏刷）**：最初把"空闲也要落盘"写成写入路径里的时间判断（`now - lastFlush >= 1s`），只有**下一次写入**到来时才会触发。VM 冒烟时暴露：服务启动后刷完最后几条就再无写入，缓冲区里的日志永远不落盘，`logs/` 目录一直是空的（stdout 有内容，文件没有）。改成在"写入后缓冲区非空且没有挂定时器"时 `time.AfterFunc(idleFlushInterval, flushIdle)`，不常驻 goroutine。新增 `TestIdleFlushWithoutFurtherWrites`（写一条后不再写，3 秒内必须在文件里看到）。

---

## 2026-12-07 增量链合并改以「体积」为主判据，份数降为硬上限（8 → 64）

**结论**：`shouldMergeDeltas` 不再按"份数到 8"合并。主判据是体积——delta 总量超过基线的 `1/deltaMergeRatio`；`maxDeltaFiles` 降级为安全阀，默认值从 8 提到 64，只防"体积一直很小但份数无限增长"。

**背景**：用户问「那我每个都只写了几KB是不是很浪费」。算下来空间不是问题（8 份 × 4KB = 32KB，占 130MB 基线的 0.024%），真正浪费的是触发条件——合并要重写整份索引（百万节点约 130MB、数秒），成本与 delta 里有多少内容**完全无关**；而不合并的代价只是启动时多 open/read 几个文件（每份几 KB，微秒级）。旧实现让"份数=8"抢在体积判断之前触发，于是每次重启只改几十个文件的场景，第 9 次重启白付一次全量重写。

**代价**：增量链可能变长（几十份），启动时按序应用的文件数变多，每份几 KB，总体仍是微秒到毫秒级；档数硬上限仍然保证不会无限增长。

**为什么保留份数上限**：病态场景真实存在——反复重启、每次只改几个文件，一天攒上千份，启动路径变成上千次 `open`，且任何一份损坏虽只跳过但状态会碎成很多片。64 是"远超日常、又不会让启动变慢"的量级。

**未做**：没有做"小补丁并进最后一份 delta"（要读旧文件改计数再整体重写，还引入"最后一份总在变"的状态，收益不如改判据直接）；没有把 `deltaMergeRatio` 的默认值改动（仍是 4）。

**验证**：
- 判定逻辑逐字复制成独立程序跑 8 个用例全过：8/32/63 份 4KB 补丁不合并、64 份合并、63 份 × 600KB（≈37MB > 基线/4）合并、体积恰好等于基线/4 不合并（严格大于才合并）、基线缺失时只看份数。
- VM 实测（3023 条目的树，基线 242312 字节，阈值 60578 字节）：连续 12 次"改一个文件 → SIGTERM → 重启"，delta 份数 1→12 线性增长、合计 5718 字节、基线**始终未被重写**（242312 不变），重启时按序应用全部 12 份（日志 `已应用增量快照 份数:12`），索引 3023 条与磁盘一致。旧实现在第 9 轮就会合并。
- 安全阀实测：把 `maxDeltaFiles` 设为 3，第 4 轮退出时日志出现 `增量链已达到合并条件，写全量基线`、delta 归零、条目仍正确（3024）。
- 主链路回归 `run2.sh` 31/31。

---

## 2026-12-07 日文件保留改由 logger 包自己清理，`maxAge` 与 `maxBackups` 同时生效（取更严的）

**结论**：`dailyRotateWriter` 新增 `cleanupOldFiles`，在**启动时**和**每次跨天切换后**各跑一次，按 `<base>.<YYYY-MM-DD>[..]<ext>` 匹配本写入器自己的历史日文件；`maxBackups`（保留份数）与 `maxAge`（保留天数）**同时生效**——超过份数或超过天数都删，实际保留 `min(天数, 份数)`。

**背景**：用户问「超出指定时间范围不会删除吗」，实测发现 `maxage: 30` / `maxbackups: 3` 对日文件**从未生效过**：lumberjack 的 `oldLogFiles()` 用 `prefixAndExt()` 从 `Filename` 推导前缀 `app.2026-12-07`，只认它自己切的 `app.2026-12-07-<时间戳>.log`，匹配不到日文件名 `app.2026-12-07.log`；加上每天都会新建一个 lumberjack 实例，前一天的实例已经 `Close`，没人回头清。探针实测：`MaxAge:30, MaxBackups:3` 下预置三份老文件，`New()` + 写入 + `Sync` + `Close` 后"超过 30 天的日文件仍存在 3/3"。

**为什么取更严而不是只按天数**：用户明确选择"两个都算"（`maxAge` 与 `maxBackups` 任一超标就删）。这与 lumberjack 文档语义一致（"keeping at most MaxBackups files, as long as none of them are older than MaxAge"），代价是 `maxage: 30` 配 `maxbackups: 3` 时实际只留 3 天——配置方必须清楚这一点，已在 `logger/README.md` 用表格写明。

**为什么放在包内而不是 `zapcore.BufferedWriteSyncer` 那条路**：清理必须知道"哪些文件属于我"，而日文件名由本包生成，只有本包能可靠解析；lumberjack 侧的 `MaxAge`/`MaxBackups` 保持传下去，仍然负责它自己切的当天 size 备份。

**代价**：启动与跨天各一次目录列举（`os.ReadDir`），日志目录通常几十个文件，微秒级；不做常驻定时器，也不扫描子目录。

**未做**：不删子目录、不递归、不支持通配；不改 `go.yaml` 的默认值（`maxsize: 100` / `maxbackups: 3` / `maxage: 30` 原样保留）。

**验证**：
- 单元测试 4 个新增用例全过：只设 `MaxAge=30` 时 40/31 天删、29/1 天留；只设 `MaxBackups=3` 时 5 份留最新 3 份；两者都设时按更严的删（40/35/10 删，5/1 留）；别的前缀 / 别的扩展名 / `app-old.log` 不误删，同名前缀的过期日文件照删。
- `go test ./logger` 全绿、`go vet ./logger` 干净、`GOOS=linux GOARCH=amd64 go build -mod=vendor -trimpath -o target\sfs-linux ./main` exit 0（44607632 字节，md5 `775bfdef831eb2f30d21d78ec124c764`）。

---

## 2026-12-07 派生字段不标脏：目录 Size 重算与字符串 Compact 不再污染 delta

**结论**：新增 `SetNodeDerived`（`main/file_entity.go:89`），只写回节点、**不进脏集合**。`rebuildDirSizes`（`main/file_save.go:365`）与 `Store.Compact`（`main/file_string_store.go:100`、`:126`）改用它；真正的外部变更仍走 `SetNode`。

**背景**：用户发现 `index.db.1.delta` 7.2MB，而一天的正常增量只有十几 KB。解析该文件：48116 条 upserts 里 **48111 条是目录、只有 5 个文件**，deletes 5 条；目录 mtime 分布在 782 个不同日期（当天只有 13 条）——证明这些目录不是"被改过"，而是被内部重算了一遍。

**根因**：`rebuildDirSizes` 在每次启动 `ReplayWAL` 之后跑（`onReplayDone`，`main/file_save.go:158-162`），把目录 Size 重算成"子树字节之和"，写回用 `SetNode(&p)`；`SetNode` 的第一件事是 `markNodeDirty(node.ID)`。于是**每重启一次，全部目录进脏集合**，下次 checkpoint 就把它们全写进 delta：48k 目录 × 约 150 字节路径 = 7.2MB。

**同类问题**：`Store.Compact()`（每天 3 点，`main/file_task.go:46`）重写每个节点的 `PathOff`/`NameOff` 后也调 `SetNode`，等于把整个索引标记为变更——凌晨 3 点之后的第一次 checkpoint 会写一份"索引那么大"的 delta。

**为什么可以不落盘**：目录 Size 是子项的派生值、字符串偏移是存储布局的派生值，两者每次启动都会重算（`rebuildDirSizes` 在 `onReplayDone` 里无条件跑；`Compact` 只在内存里重排）。delta 里记录的是**路径字符串**而不是偏移（`main/file_delta.go:248-253` 用 `Store.Get` 取字符串），应用时重新插入字符串获得新偏移，所以偏移本来就不需要持久化。

**代价**：无。脏集合变小，checkpoint 更快；派生值仍随下一次全量基线落盘。

**未做**：`repairParentLinksLocked`（`main/file_watcher.go:799`）仍用 `SetNode`——它改的是结构性父关系，且只在真的修复了不一致时才触发（`fixed > 0`），规模小，保留保守语义。

**验证**（VM，`ret2.sh`）：
- 造 500 目录 × 4 文件（2000 文件），冷启动 + 正常退出 → 写基线 `index.db` 201323 字节、无 delta。
- 启动 → 只改 1 个文件 → 退出：`index.db.0.delta` **308 字节，upserts=4（目录 3 / 文件 1）**，正好是文件本身加它的三级祖先。
- 启动 → 什么都不改 → 退出：日志 `增量快照已保存 节点数:0`、**不产生 delta**（修前这里会是 500+ 目录）。日志同时确认 `已重算目录大小 目录数:506`。
- 索引完整性：`/list` 递归 totalCount 2500 = 2000 文件 + 500 目录，与磁盘一致；主链路回归 `run2.sh` 31/31。

## 2026-12-08 内存优化四路对照：真正的杠杆是倒排后端，不是路径表合表

**结论**：100 万节点、同一份快照、同一棵树，VM 四核实测：

| 组 | 首查可用 | 稳态 RSS |
|---|---|---|
| `master` 纯内存 | 39.7 s | 3.06 GB |
| 纯内存 + 合表 | 36.0 s | 3.05 GB |
| sqlite | 6.5 s | 917 MB |
| sqlite + 合表 | 5.4 s | 817 MB |

- 「合表」在纯内存基线上只省 **13 MB（0.4%）**，在 sqlite 基线上省 **100 MB（11%）**——不是同一个量级，因为两套基线的堆构成不同。
- 2.15 GB 的差值几乎全在倒排：内存后端 1M 节点的 `roaring64` 位图常驻约 2.2 GB。
- 启动时间 sqlite 快 6–7 倍（不再重建位图索引）。
- 查询延迟四方一致（17–21 ms，都是 7 万命中的排序路径）。

**背景**：2026-12-08 用户质疑「你这个对比不是 master 上新建的分支优化内存的吗」。核实：之前的两版对照（`sfs-prev` = `dc1d3d4`、`sfs-new2` = `7b01d2d`）都在 sqlite 分支上，测出的 −84 MB 只反映合表一项，`master` 从未进入对照。于是新建 `feature/memory-only`（`b7c9eb0` = `master` + 合表）补跑四路。

**移植时唯一的冲突**：`main/file_index.go` 的 `Search`——sqlite 分支把 `IndexManager` 抽象出了 `if ngramSQLiteMode()` 分支。解决方式：保留 master 的纯内存循环，`rb.Clone()` 改 `getBitmap()+Or()`，提取完 ID 后 `putBitmap()` 归还（顺带补上了原版在「查不到分片直接 return」路径上漏归还的泄漏）。

**我此前的估算错在哪**：报过「1.9 GB → 700 MB」，那是**堆对象口径**且隐含「可以删掉 roaring 索引」；走纯内存路线就必须保留它，所以合表只能省 13 MB。3 GB 里 2.2 GB 是倒排，0.8 GB 是 Nodes + 字符串池。

**后续方向**（按收益排序）：
- sqlite 的 817 MB 里仍有约 128 MB 是建库期设的 SQLite page cache，运行期可降到 32–64 MB。
- 字符串池 1M 时约 600 MB。
- 建库峰值 3.5 GB（排序后的 5240 万条倒排 + 副本）大于稳态 817 MB，需分批落盘。

**保留意见**：`feature/memory-only` 只作对照留档，无独立价值——合表对纯内存路线收益 0.4%。



## 2026-12-07 新增 sqlite 倒排后端：`ngramBackend=sqlite`（默认仍是 memory）

**结论**：`/search` 的倒排可以落到 SQLite（`postings(gram,id)` 复合主键 `WITHOUT ROWID` + `gram_df(gram,df)`），gram 范围 1–3，长关键词切成 3 字窗口求交 + 原名 `strings.Contains` 验证。`ngramBackend: memory | sqlite`，默认 `memory`，不影响对外接口。

**背景**：用户实测生产 RSS 4.0G，要求评估"砍倒排换内存"或"换存储后端"。我给出的实测（20 万拟真中文名、块长 15–30 字）：1..3 与 1..10 的差别只在"4–10 字关键词能否命中"，1..10 的代价是 1542MB / 1677ms，1..3 是 32MB / 176ms。用户据此要求"新建一个分支，用 sqlite 上实现 ngram，不要用 FTS5 trigram"（FTS5 trigram 是固定 3 字符、没有 gram 长度参数、`detail=none` 也压不到这个量级）。

**关键设计**：
- 求交用"按 `df` 升序取最小驱动集 + 其余 `EXISTS` 探测"，等价于内存版按 cardinality 排序求交，但不物化中间集合。不用 `GROUP BY ... HAVING COUNT(*)=k`（要扫全部行），也不用 `INTERSECT`（每个分支都建临时 B 树）。
- `df` 减到 0 直接删行，否则空 gram 会长期占据驱动集第一位。
- 复用判定：`version` + `nodes` + `fingerprint`（`mix64(id ^ fnv(name))` 的累加和，与遍历顺序无关）。**只比节点数不够**：在 memory 后端跑过一段时间后库已过期、节点数却能一样，会静默复用错的库（VM 上实测到过：`报表` 应 2 条，返回 0 条且不报错）。
- 重建前必须 `searchReady = false`，否则查询会读到写了一半的库。

**代价**：写入多一次事务（每节点约 12 行 postings，39 节点 = 457 行）；`ngram.db` 与 `index.db` 各自维护；换后端时要全量重建一次。

**验证**（VM Debian 13，`/opt/sfs-run/ngsqlite4.sh`）：
- 39 节点、13 个关键词，两后端命中数**只有 1 处不同**：`2026年第三季度财务报表汇总表`（12 字）memory 0 / sqlite 1 —— 正是该后端要修的 >10 字盲区。
- 不可复用的场景：sqlite 建库 → 切 memory 新增文件 → 切回 sqlite，指纹不符触发重建，结果与 memory 一致；随后重启走 `倒排库复用已有索引`。
- 增量串行：新增后 `丙方合同`=1，删除后=0，`postings` 行数回到 457。
- 主链路 `run2.sh` 31/31。

**未做 / 已知局限**：
- 39 节点规模下查询延迟被 HTTP 开销（0.5–0.9ms）掩盖，**大库上的延迟与库体积尚未实测**；600 万节点按 12 行/节点外推约 7000 万行，需按 `postings` 实际行数再评估。
- `memory` 后端的 1..10 未改；`/search` 的关键词长度分布日志（`logger.Infow("搜索", ...)`）尚未上线采集。
- 两个后端并存，只有 `sqlite` 支持 >10 字关键词，属语义差异，需要时以 `ngramBackend` 统一。

**后续（同日）**：`sqlite` 的 gram 范围改为 1–10，与 `memory` 对齐（`ngramSQLiteVersion` 升到 2，旧库自动重建）；`>10` 字关键词不再单列能力，按 10 字窗口求交处理。建库期 `PRAGMA synchronous=OFF` + 128MB cache，写完恢复 `NORMAL`（库可从 `index.db` 重建，掉电最多多扫一次）。

10 万节点实测（VM，4 核 / 8GB，tmpfs）：

| | memory 1..10 | sqlite 1..10 |
| --- | --- | --- |
| 建库 | 3.16 s | 1 m 51 s |
| 常驻内存（RSS 增量） | ~360 MB | 0（页缓存按需） |
| 库体积 | — | 107 MB（5,342,717 行、821,605 gram）+ 79 MB WAL |
| 单关键词延迟（HTTP 含 JSON） | 0.6–0.9 ms | 0.6–1.1 ms |
| 纯索引耗时（df=7593 / df=152 / df=1） | — | 2.5 ms / 0.06 ms / 0.02 ms |
| 重启（指纹相符） | 3.2 s 重建 | 0.96 s 复用 |

**新发现的代价**：复用指纹是节点集合的哈希，**任何一个节点增删都会触发全量重建**（实测 100203→100202 差一个节点，重建 1m47s，期间 `/search` 返回 503）。按 100k 线性外推 6M：建库约 1h47m、库约 6.4GB。所以大库要真用这个后端，还需要 `nodes(id,name_hash)` 表做启动增量补丁，否则每次数据变动后的首次启动都要等一次全量建库。
**后续三次（建库提速 + 运行期攒批）**：

- 建库时不再逐行维护 `gram_df`，改为写完 `postings` 后用一条 `GROUP BY` 重建（`ngramDBBuildDF`，10 万节点 1.38 s）。实测建库 1 m 51 s → **1 m 24 s**（省 24%，不是预估的一半——逐行 upsert 打在 82 万个热点 gram 行上，比全新 B 树插入便宜）。
- `INSERT OR IGNORE` / `DELETE` 按 `RowsAffected` 判断是否真的增删，避免重复操作把 `df` 加多或减成负数。
- 运行期增删改不再"一个文件一个事务"：进 `ngramQueue` 攒批，**满 500 条或每 1 秒**提交一次（`ngramFlushInterval`），同一 `id` 在一次 flush 内只认最后一次操作（改名是 remove 旧名 + add 新名）。队列 30 万，满了丢的是索引更新而不是主索引，重建能修正。
- 全量重建期间 `ngramRebuilding` 置位，攒批线程只排队不写库，避免和 `DELETE`/`INSERT` 交错。
- `ngramDBClose` 先 `stopNgramWriter()` 把队列刷完再关库，退出前未 flush 的变更不会丢。
- 延迟入库是安全的：候选集回来后还会在 `mu.RLock` 下查 `Nodes[id]`，已删节点直接被过滤，不会返回幽灵结果；新增最多晚 1 秒可见。

VM 实测（`/opt/sfs-run/buf1.sh`，PASS=8 FAIL=0）：10 万节点重建 1 m 24 s（df 1.38 s）；`gram_df` 无 `df<=0`、抽查 30 个 gram 的 `df` 与行数一致；新增文件 1 秒内可查；`rm -rf` 5000 个文件 **72 ms**（改前约 15 s）且索引清空干净；改完立刻 SIGTERM，重启后变更仍在；主链路 31/31。

---

## 2026-12-08 内存优化按 P0→P1→P2 推进，不做整体换语言

**结论**：计划落在 `docs/内存优化计划.md`。顺序：P0（`GOMEMLIMIT` + 查询路径池化）→ P1（合表：删 `ChildTreeMap`、并 `PathMap`/`PathHashIdMap`、`TreeMap` 转 CSR）→ P2（ngram 转 CSR + PFor）。每阶段独立验收，RSS 达标即停；不做整体换 Rust，也不整体重写。

**背景**：1M 节点 RSS 1.4G（VM 实测），用户生产环境 4G 被 OOM 杀。逐项实测后确认三件事：
- 内存大头是 ngram 倒排 1.36G，树只有 0.3G；把整个项目换语言，省下的是树的 map 开销和 GC 那 170MB，动不到 1.36G。
- GC 标记成本实测 0ms（`FileNode` 零指针，`file_entity.go:45-62`），压力主要来自查询期临时分配 1–3 MB/次（`rb.Clone()`、结果切片），跟数据结构无关。
- master 的建索引 1M 只要 21s（VM 4 核 bench），"换语言提速"不成立——之前传的"30 分钟"是 SQLite 第一版未排序实现的数据，被我错安到 master 头上。

**代价**：P0 约半天，P1 2–3 天，P2 2–3 天；每阶段都要跑完整 1M 压测 + `run2.sh` 31/31，查询 p99 劣化超 10% 即回滚。

**未做**：
- 换 Rust：本机无 `rustc`/`cargo`、项目 0 处 cgo，工具链 2 天起步；省 170MB GC，不划算。真要上只做「独立进程 + IPC」形态，不做 cgo 同进程。
- 整体重写（7367 行 / 16 文件）：只换语言 1.9G→1.2G，只改结构 1.9G→0.55G，两者都做 0.38G——重写换来的边际收益最小。

---

## 2026-12-08 纯内存路线的实测天花板：倒排换 CSR+PFor + `GOMEMLIMIT` 封顶，1M 节点 1.2GB

**结论**：不换后端（仍纯内存、不落盘、不换语言），1M 节点可以稳到 **RSS 1.20GB / 峰值 1.38GB**（现状 2.83GB，**−58%**），冷查询比现状快 15–45%，建索引 38.0s → 18–23s，重启 41.4s → 22–25s。要两件事一起做：

1. **倒排索引 `roaring64` → CSR + 块内 PFOR 差值打包**：新文件 `main/file_index_csr.go`（约 560 行）+ `main/file_index_csr_test.go`。开关 `SFS_NGRAM_STORE=csr`，`SFS_NGRAM_PFOR=0` 关打包；**默认仍是 `memory`，没动默认值**。
2. **进程加 `GOMEMLIMIT`（软上限）**：1M 用 `1200MiB`；`900MiB` 也跑得动，但 GC 开始咬 CPU（建库 31.5s、查询再慢 40%）。

### 实测（VM 4 核 / 8GB / tmpfs，1,000,000 文件 + 2,000 目录 = 1,002,008 节点）

口径：`/opt/sfs-run/vm-mem.sh <bin> <tag> [env=val...]`，新树 `CLEAN=1`（删 `index.db/index.wal`）、重启 `CLEAN=0`；「就绪」= 启动到 `搜索索引构建完成`；RSS 取 `/proc/<pid>/status`；「冷查询」= 缓存未命中时一次 HTTP `/filess/search`（含排序 + JSON）。

| 配置 | 就绪(新树) | 建索引 | RSS(就绪) | RSS(空闲 25s) | 就绪(重启) | RSS(重启) |
| --- | --- | --- | --- | --- | --- | --- |
| 基线 `memory`(roaring) | 50.5 s | 38.0 s | 2,821 MB | 2,837 MB | 41.4 s | 2,831 MB |
| CSR+PFor | 30.3 s | 18.0 s | 2,150 MB | 2,150 MB | 22.2 s | 2,062 MB |
| CSR+PFor + `GOMEMLIMIT=1200MiB` | 36.4 s | 22.6 s | **1,204 MB** | **1,202 MB** | 25.3 s | 1,220 MB |
| CSR+PFor + `GOMEMLIMIT=900MiB` | 42.5 s | 31.5 s | 876 MB | 880 MB | 33.4 s | 903 MB |
| roaring + `GOMEMLIMIT=1800MiB` | 77.0 s | 64.1 s | 2,231 MB | 2,199 MB | — | — |

冷查询（同关键词、缓存冷、结果条数完全一致）：

| 关键词(命中数) | 基线 roaring | CSR+PFor | CSR+1200MiB |
| --- | --- | --- | --- |
| 汇总 (70637) | 174 ms | 148 ms | 180 ms |
| 台账 (71010) | 219 ms | 160 ms | 155 ms |
| 供应商 (70760) | 280 ms | 142 ms | 167 ms |
| 会议纪要 (70810) | 195 ms | 147 ms | 172 ms |
| 报 (137002) | 554 ms | 317 ms | 324 ms |
| 1 (353273) | 1,108 ms | 876 ms | 1,046 ms |
| 0 (1000542) | 2,961 ms | 2,627 ms | — |

`vm-mem.sh` 自带的 5 次首查（合同/报告/部/xlsx/XYZZNOMATCH）在各配置间波动在 130–460 ms，属噪声：这几条都被「7–14 万条结果的排序 + 序列化」主导，看不出索引差异。要看清索引本身，用 bench 的口径：1M 下 roaring 0.70/2.24/1.93/4.60/15.19 ms → CSR 0.34/0.62/0.79/1.85/5.09 ms（合同/报/xlsx/1/0），**倒排求交本身快 2–3 倍**。

### 机制：为什么必须两件事一起做

- bench（1M 拟真中文名）里倒排 `HeapAlloc` 从 **1,381 MB 降到 252 MB**，但只换 CSR 时进程 RSS 只从 2.83 GB 掉到 2.15 GB。差的 0.68 GB 是 Go 按 `GOGC=100` 留着的**构建期垃圾**：构建期 map 峰值 1,455 MB（`PEAK` 见 bench），冻结后虽然 `map` 被置空，堆目标仍按「活对象 × 2」算着。
- 这正好解释了计划文档 P0-1 里那句「设成 1.2 G 是错的」：那是**对 roaring 基线（活对象 1.66 GB）说的**。roaring + `1800MiB` 的实测就是反例——RSS 只降到 2.20 GB，建库 38→64 s、查询慢 2 倍，纯粹换成 CPU。CSR 把活对象压到约 0.55 GB 后，1.2 GB 才落回「活对象 × 1.25~1.5」的健康区间。
- 也就是说：**`GOMEMLIMIT` 不是压缩手段，CSR 才是；`GOMEMLIMIT` 只是把 CSR 省下来的那份垃圾真的还给 OS。**

### 数据一致性验证

- 1M 端到端：CSR 与基线在 5 个关键词上的 `total` 完全一致（70685 / 70532 / 72857 / 142930 / 0），`fileType=1`（仅目录）也一致（部：2000）。
- 单测 `main/file_index_csr_test.go`：`TestCSRMatchesRoaring`（20000 个随机中文名，与 `roaring64` 参考实现逐 id 对拍，阶段＝初次构建 / 增删 200 / 删后加回 50，`PFOR=1` 与 `PFOR=0` 两遍）、`TestCSRGramList`、`TestCSRFirstBlock`、`TestCSRDirID` 全过。跑法：`GOOS=linux GOARCH=amd64 go test -c -o /tmp/main.test ./main` → scp 到 VM → `./main.test -test.run TestCSR -test.v`（Windows 本机编不了 `main` 包：`unix.Stat_t` 等 Linux 专有符号）。

### 三个踩过的坑（都是"少/多几条"型静默错，不是崩溃）

1. **CSR 的块不能跨 gram 共享**。id 是哈希顺序排的，gram A 的末值可能远大于 gram B 的首值；跨 gram 的块打包时出现"负差值"回绕成巨大值，整块解错（实测「合同」少 96 个 id）。修法：块按 gram 对齐，`blkStart[g]` 记录每 gram 的起始块号，末块允许不满。
2. **驱动集要把 CSR 流和 overlay 归并去重**。同一 id 既在 CSR 又在 overlay.adds（删了又加回）时只出一次，否则结果重复（实测「合同」多 6 个）。
3. **目录位在 id 的最高位**（`main/file_entity.go:70` `IsDirMask = 1 << 63`）。最初 `csrID` 直接判 `id > math.MaxUint32` 跳过，于是**2000 个目录名整批丢了**（「部」72857 → 70857，目录查询永远 0 条）。修法：低 31 位放真实 id、bit31 存目录位（`csrID`/`csrExpand`），`TestCSRDirID` 锁死这个回归。

### 未做 / 待拍板

- **`memLimit` 配置项没接**：现在只能用环境变量 `GOMEMLIMIT`。要不要做成 `go.yaml` 的 `memLimit`、默认给多少（1M→1.2G 是按「活对象×1.3」推的，得按实际库大小给），需要拍板后再改。
- **`GOGC` 没调**：计划里提到 100→200，本轮没测；CSR 的构建期垃圾靠 `GOMEMLIMIT` 回收就够了。
- **P0-2 查询期池化、P1 合表 / `TreeMap` 转 CSR 未做**：本轮目标是"纯内存下倒排这条主线能到哪"，其余仍按计划排队。
- **`overlay` 压实（`csrCompactionThreshold=100000`）只留了常量和路径，没有压测**：长期运行的写放大还没验证。
- **CSR 后端默认值未切换**：先留在 `SFS_NGRAM_STORE=csr` 开关后面，等 `memLimit` 和一轮长稳测试再议。

## 2026-12-08 CPU/GC 实测：空闲零成本，代价全在查询期，封顶 1.2GB 几乎免费

同一棵 1M 节点测试树、VM 4 核/8GB、`GODEBUG=gctrace=1`、缓存清空后的 **32 次冷查询**（8 关键词 × sortBy/sortOrder 四种组合，不含 1M 命中超宽查询），脚本 `/opt/sfs-run/cpu2.sh`。

| 配置 | 查询合计 | 进程 CPU | 单请求 CPU | 最慢单次 | GC 次数 | GC 平均 P | 最大停顿 |
|---|---|---|---|---|---|---|---|
| roaring 基线 | 24,703ms | 29,260ms | 914ms | 14,844ms | 1 | 2% | 0.23ms |
| CSR+PFor | 9,463ms | 10,070ms | 314ms | 853ms | 2 | 0% | 0.27ms |
| CSR+`GOMEMLIMIT=1200MiB` | 9,703ms | 10,610ms | 331ms | 860ms | 6 | 1% | 0.38ms |
| CSR+`GOMEMLIMIT=900MiB` | 11,007ms | 15,280ms | 477ms | 1,118ms | 43 | 6% | 2.70ms |

- **空闲 20s：四组全部 CPU 0%、GC 0 次**。纯内存结构不分配、无后台任务，`GOMEMLIMIT` 不会带来周期 GC。
- **GC 成本跟活对象成正比**：roaring 活堆 2,277MB、目标 3,358MB，一次并发标记要 1.3–3.2s（累计 2.6–6.6s CPU），期间 GC assist 抢走查询的 CPU，把单次 `xlsx`（14.3 万命中）排序查询拖到 8.6–14.8s；CSR 活堆 764–787MB、目标 1.5–2.3GB，同一次标记只要 36–483ms。
- **封顶 1.2GB 在正常查询上几乎免费**（+5% CPU），因为活堆只有 764MB，1.2GB 的预算很宽松；代价出现在超宽查询上：1M 命中的 4 次排序查询把 GC 逼到 129 次、CPU 3.2×（132s vs 41.7s）。
- **封顶 900MiB** 在正常查询上 +16% 墙钟、+52% 单请求 CPU，最大停顿仍只有 2.7ms（用户完全无感），但预算只剩 900−764=136MB。
- 停顿始终不是问题（四组最大 2.7ms），问题在并发标记的 CPU 占用与 OOM 风险。roaring 基线在 1M 命中查询下曾被内核 OOM 杀掉（anon-rss 3,889,808kB），同一负载 CSR 无压力 —— 说明 1M 量级的风险点是**查询期瞬时内存**，不是索引常驻内存。
- 结论：`GOMEMLIMIT` 应作为「防 OOM 保险」而不是「常态紧箍」，1.2–1.5GB 是合理档位；到 1M 节点后，真正需要优化的是结果集物化路径（排序/JSON 把全部命中拉进内存），而不是索引本身。

## 2026-12-08 并发压测：4 核能吃满，roaring 在并发下直接打死整机

8 并发 × 25 次 = 200 次查询（8 关键词 × 四种排序组合轮转），脚本 `/opt/sfs-run/conc.sh`；占用率 = 进程 CPU ÷ 墙钟，折合 4 核百分比。

| 配置 | 墙钟 | 进程 CPU | 占用率 | 吞吐 | avg | p50 | p95 | max | GC 次数 | 最大停顿 | HWM |
|---|---|---|---|---|---|---|---|---|---|---|---|
| CSR+PFor | 5,554ms | 15,710ms | **283%（2.83 核）** | **36.0 次/秒** | 174ms | 4ms | 1,300ms | 2,346ms | 3 | 1.68ms | 2.54GB |
| CSR+`GOMEMLIMIT=1200MiB` | 5,656ms | 16,380ms | 290% | 35.4 次/秒 | 176ms | 5ms | 1,366ms | 2,524ms | 6 | 11.40ms | 1.45GB |
| CSR+`GOMEMLIMIT=900MiB` | 8,233ms | 24,880ms | 302% | 24.3 次/秒 | 262ms | 7ms | 2,123ms | 4,463ms | 47 | 7.09ms | 1.34GB |
| roaring 基线 | — | — | — | **无法完成：整机失联** | — | — | — | — | — | — | — |

- **roaring 组把测试机打到失联**：ping 通但 sshd 无法完成 banner 交换，等待 6 分钟无恢复，只能 `vmrun -T ws reset` 硬重启。与前面 40 次串行查询时被 OOM 杀掉（anon-rss 3,889,808kB）是同一个病：1M 量级下 roaring 版的并发能力实际为 0。
- **CSR 在 8 并发下用掉 2.83 核、36 次/秒**，还没打满 4 核，瓶颈在单请求的串行段而非 CPU 总量。p50 只有 4ms 是 `searchCache` 命中，冷查询落在 p95≈1.3s。
- **1.2GB 封顶在并发下依然几乎免费**：吞吐 35.4 vs 36.0（−2%）、CPU +4%、最大停顿 11.4ms（vs 1.68ms，仍在 12ms 级）。
- **900MiB 掉得明显**：吞吐 −32%、CPU +58%、GC 47 次占 8%、p95 翻到 2.1s。活堆 764MB 时 900MB 的预算只剩 136MB，并发一挤就进 GC 抖动。
- 结论不变但更硬：`GOMEMLIMIT` 取 1.2–1.5GB；roaring 后端不要上 1M 节点的生产环境（并发即崩），CSR 才是这条量级的可行选项。

## 2026-12-08 Rust 重写设计：先只批 M0–M1，理由是部署形态而不是速度

用户提出「用 Rust 重写项目怎么设计」，产出 `docs/rust重写设计.md`（模块映射、SoA/CSR/预排数组数据结构、croaring 选型、四阶段迁移、验收线、风险）。

- **结论**：重写的正当理由只有三条——要跑进 512MB–1GB 容器（Go 的 CSR 稳态已 1.45GB，压到 900MiB 换来 GC 43 次、单请求 CPU +52%）、要编译期拦住「顺手写 map」的回归、要单机 500 万–1000 万节点。**「快 2 倍」不是理由**：最贵的 `sortResults`（`main/file_index.go:666`）2.6s 是 4000 万次 map 查造成的，留在 Go 里也能修。
- **目标线**（1M 节点，对齐本轮实测）：RSS ≤750MB、建库 ≤10s、32 次冷查询 ≤3,000ms（现状 9,463ms）、最慢单次 ≤300ms（现状 853ms）、8 并发 ≥60 次/秒（现状 36.0）、p95 ≤700ms（现状 1,300ms）。
- **关键选型**：节点 SoA（id=u32 下标，目录位从 `1<<63` 搬到 flags）、目录树 CSR（替代 `map[uint64]map[uint64]struct{}`，每关系 48B→4B）、倒排起步用 `croaring`（行为最接近已实测的 CSR+PFor）、排序走「预排数组 + 位图过滤」、HTTP 用 axum、SQLite 用 rusqlite bundled、监听用 notify。
- **迁移**：M0 `sfs-migrate` 读 Go 快照 → M1 只读端点 + 双跑逐字节对比 → M2 写入与持久化 → M3 写端点与历史 → M4 灰度（nginx 切上游即回退）。**只批准 M0–M1（3–4 周）**，用产出的基准决定是否投 M2。
- **未决**：对外 id 的稳定性（数组下标在 `compact()` 后会变，需 `stable_id` 映射或沿用现分配器）必须在 M1 前定案，否则改前端；`gram 表 vs postings` 各占多少内存要先用 Go 快照量出来才能定倒排选型。
- 文档同时写明：无论是否重写，Go 侧都该做 `sortResults` 预排数组化与 `Nodes`/`TreeMap` 换 SoA+CSR——做完之后重写的收益上限会从 2× 掉到 1.2×，这恰好让「重写理由」变得干净（只剩部署形态与治理）。
- **补充（设计细节易错点）**：「预排数组 + 位图过滤 + 凑够就停」拿不到 `Total`——`len(out)` 只有 20 条。必须改用 `hit.GetCardinality()`（O(1)）取总数；目录/文件拆分也不能遍历：目录 id 的 `IsDirMask=1<<63` 使高 16 位恒为 `0x8000`，roaring64 按高 16 位分桶，故目录集合天然是单独一桶，取该桶基数即可（现状 `main/file_index.go:574-583` 那 100 万次 map 查是纯浪费）。Rust 侧用 u32 id 时改为单维护一张 `dirs` 位图，语义等价。过滤叠加（`fileType=仅文件夹` 且目录占 1%）会把扫描放大到 2000 个元素，解法是给目录单独一份预排数组。
- **勘误（基数不是严格 O(1)）**：`GetCardinality()` 实为遍历容器求和（`roaring.go:1010-1016`）；`arrayContainer` 是 `len(content)`、`bitmapContainer` 是维护好的 `cardinality` 字段（都是 O(1)），但 `runContainer16` 源码注释 `// have to compute it`、现场求和各段长度（O(run 数)）。对 1M 位图容器数最多 2 个（目录 id 高 32 位恒 `0x80000000`、文件恒 `0`，roaring64 按高 32 位分容器），故实测等价常数。目录数改用 `hit.AndCardinality(dirs)`（`roaring64.go:551`，无分配）——roaring64 **没有**按 key 取单个容器的公开 API，原「取该桶基数」的说法在实现上走不通。id 若为哈希值（`PathHashIdMap`）则容器数可达上万，该常数性失效。

## 2026-12-09 新建 `feature/rust-index`：只做 M1 索引核心 + 对拍基准

用户指令：新建分支用 Rust 实现。分支从 `feature/sqlite-mem-compact` 拉出，代码在 `rust/`（crate 名 `sfs-index`）。

- **范围 = 设计文档的 M1**：只取代「建库 + 搜索」主线，**不含** HTTP/auth/SQLite/notify。理由：M1 的产出（内存/建库/查询/并发四组数字）正是「要不要投 M2」的唯一判据；全网关端口的移植在收益未验证前是纯浪费。
- **已落地结构**（7 个模块，`rust/src/`）：`node.rs` SoA（id=u32 下标，`alive` 墓碑、`first_child/next_sibling` 邻接）= 取代 `map[uint64]*FileNode`+`TreeMap`；`pool.rs` 名字池（off/len）= 取代 `NameBytes`；`ngram.rs` gram→roaring 倒排（驱动集取最小基数求交）= 取代 `ngram_sqlite.go` 倒排；`sortidx.rs` 三份预排数组（`by_time` 降序、`by_name`/`by_size` 升序，增量插入用 `partition_point`+`Vec::insert` 保留 O(n) 真实成本）= 取代 `TimeIdx/NameIdx/SizeIdx`；`engine.rs` `search`= 位图算总数 + 预排数组扫出本页 = 取代 `Search`+`sortResults`；`gen.rs` 同分布合成树；`bench.rs` 同口径压测。
- **改掉的两处 Go 现状**：① `Total` 走位图基数，不再物化全部结果；② `file_type` 用 `hit ∩ dirs` 算，不再遍历 100 万次 `Nodes[id].IsDir`（`main/file_index.go:574-583`）。这两条就是设计文档里「留在 Go 也能做」的部分，Rust 只是顺手做对。
- **偏离设计文档的选型**：倒排用纯 Rust 的 `roaring` crate 而非 `croaring`。理由是 `croaring` 需要 C 工具链（`cc`/`make`）才能编，先拿可比数字；容器策略有差异（croaring 更爱 run 容器），需要精确对齐时换依赖重跑。
- **id 语义**：u32 下标 + `alive` 墓碑，删除不回收、不复用，对齐 Go `lastID` 单调递增；**未实现** `compact()` 重排（Go 在失效 >10% 时触发）。对外 id 稳定性问题（设计文档 §4.6）仍未定案。
- **子树筛选**：`Engine::candidates` 现在是真遍历子树收集 id 再建位图（O(子树)）；设计文档里的「DFS 先序 id + `Rank(hi)-Rank(lo-1)`」未做——因为改 id 分配顺序会破坏与 Go 的 id 对拍。
- **未验证**：本机（Windows）与测试机都没有 Rust 工具链，代码**尚未编译**。下一步需在 VM 装 rustup + 编译 + 跑 `bench --nodes 1000000`，再与 Go 的 CSR/ roaring 两组数字并表。
- 对拍口径、已知差异（本 crate 当前按**字节**取 2..=8 gram，而 Go 是 `MinGram=1/MaxGram=10` + `ToLower` + 按 `[^\p{L}\p{Nd}]+` 分块后按 **rune** 取窗口；无查询缓存；root 不入倒排）写在 `rust/README.md`，改代码时同步更新该文件的「差异」清单。

## 2026-12-09 Rust 索引第一版实测：结构层赢 4.3×，倒排层被「每 gram 一个堆对象」拖死

工具链装好后第一轮实测（VM Debian 13 / 4 核 / 7.9G，合成树 1M 节点 = 11111 目录 + 988889 文件）：

- 第一版（`gram → RoaringBitmap`）：建库 `54.7s`、RSS `1944MB`（结构 70MB + 倒排 1874MB）；32 次冷查询合计 `24ms`；8×25 并发 `3463 次/秒`。
- 对照 Go：CSR `13.2s / 1454MB`（倒排 ~1156MB）、roaring `26.9s / 2150MB`（倒排 ~1852MB）。**倒排层 Rust 与 Go roaring 几乎相同（1874 vs 1852），差异只在结构层（70 vs 298MB）**。
- 归因：`1874MB ÷ 4.4M gram ≈ 425 字节/gram`，而内容只有 ~40 字节。4.4M 个 gram 就是 4.4M 次独立小分配（每个 bitmap 一个对象 + `HashMap` 的 `Box<[u8]>` key 各一次），分配器元数据与对齐吃掉一个数量级。**这不是语言差异，是「每 gram 一个对象」的代价。**
- 结构层对照：`--gram-max 0`（只建结构）实测 `1.3s / 70MB`，对 Go 结构层 298MB = **4.3×**，与「结构体数组、无对象头、无 GC」的预期一致。

据此重写 `rust/src/ngram.rs` 为「**CSR 基线 + 只追加增量层**」：`keys`（gram 字节拼池）+ `ent`（每 gram 16B：偏移/长度/起点/个数）+ `postings`（全部 id 拼池，每 gram 一段升序）；增量是 `HashMap<gram, Vec<u32>>`，阈值 = `max(5 万, 基线规模)` 触发整体重建（翻倍式，重建次数 O(log N)）；查询两段归并求交；删除靠结构层 `alive` 墓碑过滤，倒排只增不删。

- 第二版实测：建库 `44.7s`、RSS `927MB`（倒排逻辑占用 585MB / 109M 条 posting）、查询 `4–5ms`（含 `contains` 精确校验）、并发 `432–505 次/秒`、峰值 `1831MB`。
- 仍然慢的原因（已定位，未做完）：`109M` 条 posting 全部先落进 `HashMap<Box<[u8]>, Vec<u32>>` 再整体重建，重建时每次都要对 4.4M 个 key 排序 + 全量复制；RSS 与逻辑占用差 340MB 是 glibc 碎片（释放后不还给 OS）。**正解是 Go CSR 那套：两遍扫描（先计数、前缀和、再按游标填充），完全不要中间的 per-gram `Vec`**——预计建库降到个位数秒、峰值降到 ~600MB。
- 口径警告：本表**不能与 Go 直接比**——合成树的 gram 分布不同（同关键词 `xlsx`：Rust 82639 vs Go 143k），且 Rust 的 `Total` 走 `contains` 精确校验。要可比必须让 Rust 读 Go 导出的同一棵树的二进制快照（未做）。

## 2026-12-09 语义对齐后的 Rust 实测：内存 1.04GB（比 Go CSR 低 28%），建库/查询仍慢

按「把两边切分语义统一」的要求，把 `rust/src` 的 gram 切分、大小写、词表全部对齐 Go 之后重测（同一台 VM，合成树 1M 节点 = 11111 目录 + 988889 文件）。

**对齐做了什么**
- gram 切分：`main/file_index.go:36-52` 是 `MinGram=1`、`MaxGram=10`，先 `ToLower`、按 `[^\p{L}\p{Nd}]+` 分块、块内按 **rune** 取窗口。Rust 原来是「整条字节流 × 2..=8 字节窗口」，跨 `.`/`_`/数字边界产生大量废 gram。现改为 `rust/src/ngram.rs` 的 `gram_ranges()`（分块 + 字符窗口）+ `add()` 里栈上 ASCII 折叠。
- 大小写：Go 是 `strings.ToLower(fileName)` 后 contains；Rust 改成 `lower_of()` / `contains_ci()` 零分配字节级折叠。
- 词表/扩展名/命名：`rust/src/gen.rs` 与 `bench_master/main.go:91-108` 完全一致（48 词 × 2..=5 个词直接拼接 + `_%05d` + 7 种扩展名），两边分布相同（RNG 不同、抽样不同）。

**实测（1M 节点，全部同一棵树规模）**

| 版本 | 建库 | 稳态 RSS | 峰值 | gram 数 | 倒排条目 | 查询均值/最慢 | 8 并发吞吐 |
|---|---|---|---|---|---|---|---|
| Go roaring（main） | 22.6s | 2150MB | – | – | ~1.58 亿 | 0.58ms | 1844/s |
| Go CSR（bench_tmp） | 13.2s | 1454MB | – | – | 158M | 0.62/0.9ms | 9600/s |
| Rust 旧（字节 2..8） | 44.7s | 927MB | 1831MB | 4.42M | 109M | 4–5ms | 432–505/s |
| Rust 新（字符 1..10、对齐） | **21s** | **1040MB** | 1629MB | 5.30M | 60.0M | **2ms / 5ms** | 1035/s |

**结论**
- 内存：Rust 1040MB 是三者最低，比 Go CSR 低 28%、比 roaring 低 52%。这是「结构体数组 + 无 GC + 无对象头」的真实收益，和第一版结构层 70MB vs 298MB 的 4.3× 同源。
- 建库：Rust 21s vs Go CSR 13.2s（慢 60%）。差距来自 6000 万次哈希表插入 + 530 万次键分配 + 末尾一次整体折叠（峰值 1.63GB）；Go 用两遍扫描（计数 → 前缀和 → 游标填充），没有哈希表也没有折叠。
- 查询：Rust 2ms vs Go 0.6ms（慢 3×）。已做的两个优化各砍一半：① 关键词本身是一条 gram 时（`ngram.rs:keyword_is_gram`）跳过 contains 校验（141k 候选 × 名字扫描 ≈ 3ms）；② 校验从 `to_lowercase().contains()` 改成零分配字节扫描（29ms → 13ms）。剩下的是每次查询 5.3M 元素二分 + 驱动集 `Vec` 分配 + 转 RoaringBitmap。
- 并发：1035/s vs Go 9600/s。瓶颈在每次查询分配百 KB 级临时 `Vec`，8 线程下 glibc malloc 争用。
- 关键词总量现在可对：`xlsx` 141677（期望 988889/7=141270）、`合同` 70097、`报告` 70149，与 Go 同分布树的抽样差异 <1%。

**下一步（按收益排序）**：① 倒排改两遍扫描，去掉 delta 哈希表与折叠 → 建库进个位数秒、峰值降到 ~700MB；② 查询免中间 `Vec`（直接对 RoaringBitmap 求交、复用缓冲）→ 追平 0.6ms 档；③ 二进制快照对拍（Go 导出 `SFSIDX01`，Rust `--tree` 读入）→ 逐关键词 `total` 全等，把「分布相同」升级成「同一棵树」。

## 2026-12-09 两遍扫描 + 查询零分配落地：Rust 建库 9.3s / 内存 391MB / 并发 1650 次每秒

按「都做下」做完上一轮列的两项优化（分支 `feature/rust-index`）。

**改动**
1. `rust/src/ngram.rs`：键从 `Box<[u8]>` 换成 64 位 FxHash（`gram_hash()`），表项从 32B 的 `{off,len,start,count}` 压成 8B 的 `Ent{start,count}`；`build_bulk()` 走两遍扫描——第一遍只数（`FxMap<u64,u32>`），第二遍排序键 + 前缀和 + `vec![0u32; total]` + 游标回填，同名字内重复 gram 用「与前一条相同则跳过」去重；`compact()`、`delta`、`rebuild()` 全部删除。
2. `rust/src/engine.rs`：新增线程本地 `Scratch`（`thread_local! RefCell`），查询全程复用 `Vec` 缓冲；`fill_bitmap` 用 `clear()+push()`（RoaringBitmap 容量复用，不重新分配）；`keyword_into()` 把中间 id 集合直接写进 `out`，不再返回 `Vec`；`file_type` 计数改成「遍历 dirs 位图 + `hit.contains()`」，避免遍历 100 万节点。
3. `rust/src/gen.rs`：建库期 `insert()` 换成只维护结构层的 `push_node()`。

**实测（1M 节点，同一台 VM）**

| 指标 | 上一版 Rust | 现在 | Go CSR（参照） |
|---|---|---|---|
| 建库 | 21.0s | **9.28s** | 13.2s |
| 建库后 RSS | 1040MB | **391MB** | 1454MB |
| 峰值 RSS | 1629MB | **536MB** | – |
| 32 次冷查询 | 77ms | **75ms**（均值 2ms、最慢 10ms） | 9463ms（含中文 toLower 开销） |
| 8 并发吞吐 | 1035/s | **1650/s** | 9600/s |

- 内存比设计文档推算的 473MB 还低：哈希键 42MB（5.3M×8B）+ 表项 42MB（5.3M×8B）+ 倒排 240MB（5996 万×4B）= 324MB，加结构层 67MB 结构与 `alive`/`type`/`size` 共 403MB，实测 391MB（分配器按 4KB 页计把零头舍掉了）。
- **查询总量用暴力扫描逐项验过**：新增 `sfs-index check` 子命令，对全部存活名字做 `to_lowercase().contains()` 暴力计数，与索引 `total` 比：`部` 70451=70451、`合同` 70097=70097、`xlsx` 141677=141677、`2021` 299=299，全等。两遍扫描的去重逻辑没丢条目。
- 修了一个真 bug：`keyword_hashes` 复用 `GramScratch.ranges` 却没 `clear()`，上一关键词的窗口区间残留在下一关键词上，`xlsx`(4 字节) 之后查 `合同`(6 字节) 直接 panic `range end index 6 out of range for slice of length 4`。
- 剩余差距：查询 2ms vs Go 0.6ms，主要差在 5.3M 元素二分（每次 8 条 gram）+ 驱动集取 id（比 Go 的「16B 表项 + 字节池」多一次跳转）；并发 1650 vs 9600，差在每次查询仍要过一次 `Vec` 拷贝和三个临时位图构造。

---

## 2026-12-09 查询路径去掉中间位图 + 修重复 gram 计数：Rust 8.8s / 384MB / 5401 次每秒

- 背景：分阶段探针（`rust/src/engine.rs` 的 `pub mod timing`）显示 141,677 命中的 `xlsx` 查询里，查表 5150µs、**建位图 12734µs**、取页 30µs——最大开销是把候选 id 逐条 `push` 进 RoaringBitmap，而这步只为算 `Total` 和目录过滤。
- 改法：`Scratch` 删掉 `hit` 位图（保留 `sub` 仅 root 过滤用）；`count_by_file_type` 改成遍历 `self.dirs` 在升序候选里 `binary_search`；`search_with` 加空候选短路，取页成员判断 改 `binary_search` 判否；root 过滤改 `buf.retain(|&id| sub.contains(id))`。
- 顺带修掉一个真 bug（`check` 子命令暴露的）：`build_bulk` 第一遍按「出现次数」计数，第二遍却用「与前一次写入相同 id 就跳过」去重（如 `合同合同` 这种同名重复 gram），块尾留下未写的 0 槽，导致 `部` 的候选 72545 vs 暴力 70451（假阳性 2094 全是 id=0、漏掉 174）。修法：第二遍改用 `last[gram]=id` 数组判重（O(1)），第三遍按 `cursor-start` 压掉块尾空槽并改 `ent.count`，`postings.truncate` 后 `shrink_to_fit`；增量 `add` 也改成先把同名字的 hash `sort+dedup` 再入 delta。
- **实测（1M 节点、同一台 VM）**：建库 **8.82s**、建库后 RSS **384MB**、峰值 557MB、倒排 **5777 万**条（去重后少 218 万）、32 次冷查询 **25ms**（均值 0ms、最慢 4ms）、8 并发 **5400.6 次/秒**、查询后 RSS 388MB。
- **正确性**：`sfs-index check` 暴力扫描 vs 索引 `total` 全等 —— 部 70451、合同 70097、xlsx 141677、2021 299，假阳性 0、漏掉 0。
- 结论：Go CSR 的查询之所以快，是因为它压根不建位图、纯归并比较；现在这条路径与它同构，差距只剩「5.3M 键二分」与「16B 表项一次跳转」。

## 2026-12-09 命中集判定换成 epoch 标记数组 + 单 gram 关键词免求交：8ms / 32 次、7206 次每秒

- 起因：单独给 `2021`（299 命中）计时，得到 查表 1087µs + 取页 1605µs、总 2.7ms，两处都与「二分查表」无关。
- 改法一（查表）：`engine.rs` 的 `keyword_into` 在 `keyword_is_gram(lowered)` 成立时直接 `fill_hash(gram_hash(整词))`，不再跟 `2`/`0`/`1`/`20`… 这些 df 上十万的子 gram 求交——整词倒排本身就是精确集。`2021` 的查表从 1087µs 降到微秒级。
- 改法二（取页）：候选集灌进每线程的 `Scratch.mark: Vec<u32>`（1M×4B=4MB），用 `epoch` 自增代替清零；扫预排数组时 `mark[id] == epoch` 一次数组读判成员，取代每条候选集 `binary_search`（299 命中时是 100 万 × 8 次比较 ≈ 800 万次）。
- **实测（1M 节点，同一台 VM）**：32 次冷查询 **25ms → 8ms**（均值 0ms、最慢 4ms）；8 并发 **5400.6 → 7206.0 次/秒**（Go CSR 9600 的 75%）；建库 9.9s、建库后 RSS 382MB、查询后 421MB（每线程 +4MB 标记数组）。
- 正确性：`check` 四关键词仍全等（部 70451 / 合同 70097 / xlsx 141677 / 2021 299，假阳性 0、漏掉 0）。
- 遗留：取页仍是扫满 100 万条预排数组（每次约 185µs），与命中数无关；要再压就得给三份预排数组各配一张 `rank[id]` 反查表（3×4MB），候选集小（<4 万）时直接按 rank 取 top-K，可把 `2021` 这类查询的取页从 185µs 降到 10µs 内。

## 2026-12-09 决定：服务层整体换成 Rust（sfsd），分三阶段交付

- 决策：索引层保持 `rust/` 现有实现不变，新增 `sfsd` 二进制承接 Go `main` 的 12 条 `/filess/*` 路由 + `/static/*` + `/`，对外契约逐字段一致（HTTP 恒 200 + `{status,message,data}` 封套、`token` 头 HS256、无结果时 `offset=0,total=0` 的怪癖都照抄）。设计文档：`docs/rust服务层设计.md`。
- 为什么不是「只换索引层」：用户要求服务层一起换；这也是唯一能彻底摆脱 Go 侧 `GOMEMLIMIT`/GC 与 `searchCache` 失效逻辑割裂问题的路径。
- 分三阶段，每阶段可独立跑、可回退：① HTTP + login + search（含 5 分钟缓存与写时失效）+ 静态文件，跑 19102 与 Go 的 9102 并排对拍；② list/digest/changed/history 读 + inotify watcher + 快照格式双向兼容；③ create/delete/deleteInvalid/exportInvalid/openUrl + `deleted_items` 写路径（含 `moved_out`/`reconcile` 三态 reason 与 3 秒静默批提交）。
- 技术选择：不引 axum/tokio，std `TcpListener` + 现有 `pool.rs` 线程池；阶段 1 只加 `serde/serde_json/sha2/hmac/base64/serde_yaml`，阶段 2 加 `libc`，阶段 3 加 `rusqlite(bundled)`。
- 最大的正确性风险在阶段 3：历史表语义（`main/file_history.go:26-27` 三态 reason、`:41 histFlushSilence = 3s`、`:369` 退出 flush）与 `main/file_watcher.go:1086 remove()` 的 `record` 开关耦合，属「无文档的状态机」。约束：**对拍夹具先绿，阶段 3 才开工**。
- 口径更正（顺带记录）：`docs/DECISIONS.md` 里 `Go CSR（bench_tmp）… 8 并发吞吐 9600/s` 那一行不可复现——`bench_tmp/` 无并发代码；Go 服务端 1M 实测是 36.0 次/秒（`/opt/sfs-run/conc-csr.log`），其 9600/s 含 `CacheTTL = 5 * time.Minute` 命中路径（`main/file_index.go:22`、`:505`）。今后对比一律注明「冷查询/缓存命中」。

## 2026-12-09 阶段 1 完成：sfsd 的 login/search/静态文件与 Go 对拍 117 组零差异

- 交付：`rust/src/server/{mod,http,auth,cache,index,api}.rs` + `rust/src/bin/sfsd.rs`，`sfsd` 监听 19102 与 Go 的 9102 并排运行；`/filess/login`（HS256，与 Go 共用 `jwtSecret`）、`/filess/search`（含 5 分钟结果缓存）、`/static/*`、`/` 可用，其余路由明确回 `404 not implemented yet`。
- 对拍（2 万节点样本 `/tmp/cmp/root`：40 目录 × 2 层、20000 文件，两边同一 `go.yaml`）：13 组关键词 × 3 种 `fileType` × 3 组排序 = **117 组请求，按 path 排序后的结果集合与 total 全部相同**；交叉验签双向 200；`limit=7` 逐页拼到底 = 全量（784 条，无重复）；空页两边都是 `total=0, offset=4757`；无 token 两边都是裸 401。
- 延迟（同一台 VM，HTTP 往返含在内）：冷查询 200 次 Go **1.33ms** / Rust **0.96ms**；热查询（命中缓存）Go 1.16ms / Rust 0.93ms；`offset=4000` 深翻页两边 < 2.3ms。
- **对拍暴露的三条 Go 查询规则**（读源码确认，`main/file_index_csr.go:481`）：① 关键词被当成**一个整 gram** 去 hash 二分，不切块也不做子串校验，而建库时按 `splitRegexp = [^\p{L}\p{Nd}]+` 切块取 1..10 字 gram —— 于是跨切块（`Q2023`、`2023_`）和 >10 字的关键词在 Go 侧**恒为 0 结果**；② 查询不转小写（建库转），`XLSX`/`D35` 恒 0；③ 多关键词里任一查不到即整次返回空。
- 决策：`strict_keywords` 默认 `true`，在 `rust/src/server/index.rs:keyword_is_strict` 复刻上述三条，换取「同输入同输出」；`sfsd --loose` 切到「小写 + 子串」语义（能多命中，如 `Q2023`、`XLSX`），只在确定不切回 Go 时开。
- 阶段 1 未闭合项（留给阶段 2/3）：响应 `invalid` 恒 `false`（Go 的 Invalid 由删除审计维护）；Rust 给每个 root 多建 1 个根节点，`node_count` 比 Go 多 `len(roots)`；Go 的 `sort.Slice` 不稳定，跨实现只比同键集合不比逐条顺序。
- 工具：`rust/tools/{mkdata,cmp_api,lat}.py`（造数、集合对拍、延迟对拍）。

## 2026-12-09 阶段 2 完成：sfsd 的 list/digest/changed + inotify 增量对账

- 交付：`rust/src/server/tree.rs`（ListDir/DigestDir/QueryChange + 游标），`api.rs` 三组接口，`rust/src/server/watch.rs`（inotify 线程 + 500ms 防抖 + 按目录对账），`sfsd` 新增 `--no-watch`；配置新增 `watch`/`watchDebounceMs`。
- 设计取舍：**不做 Go 那种逐事件插一个/删一个**，改为「脏目录 read_dir 与索引直系子项比一遍」，缺的补、多的删、size/mtime 变了的改。理由：inotify 事件本身不携带「目录当前状态」，逐事件维护在删目录树、搬目录这类场景必须靠猜；一次 readdir 拿到真相，代码与状态机都短。代价是每次对账要 readdir 整个脏目录（1M 语料单目录 260 条，可忽略）。
- 对拍（同一份 `/tmp/cmp/root`：40 目录 × 260 文件 + 40 子目录 = 10883 节点，mtime 逐条唯一）：
  - 静态矩阵（list 3 路径 × recursive 三态 × onlyDirs/onlyFiles 四态 × 3 排序 × 2 方向 × offset2/limit5，加边界与游标翻页、digest 9 组、changed 9 组时间 × recursive × includeDirs）→ **仅 1 处差异**：`sortBy=1,sortOrder=0,onlyDirs,recursive` 时 8 个同名 `子目录N` 的页内顺序。两边集合完全相同、Go 自身三次运行也一致，说明平局由各自内部 id / 不稳定排序决定，跨实现不可比。
  - 增量 10 步（新建/改大小/重命名/跨目录搬移/新建嵌套目录/删文件/删整棵目录树/目录改名/搜索侧新建/30 个突发写与删）→ **0 失败**，每步 3s 后按集合比对 list，两边 count 与条目完全一致。
- **增量后不要再拿 Go 当基准**（实测）：Go 在增量场景会与磁盘脱节——`/tmp/cmp/root` 的 40 个目录字节数在删改后比磁盘少 26527；目录被删后重建，Go 仍按旧类型/旧排序数组返回（`子目录0` 被排到 146 位，按名的正确位置是第 2）。Rust 侧全部跟随磁盘真实状态（`os.walk` 逐目录核对 size/isDir 全对）。结论：**增量对拍一律以磁盘为基准**，Go 只用于「静态快照」的语义对照。
- 已修的三个对拍缺陷（都不是 Go 的怪癖，是我们的 bug）：① 删除只打墓碑而不从结果里过滤 → list 里仍出现已删节点，所有查询入口按 `alive` 过滤；② 新建/搬入目录的累计字节为 0（`push_node` 只写单节点）→ `roll_subtree_sizes(start)` 补卷算再 `ancestors_add`；③ 同一批里父目录先被删、子项又被单独对账到 → `remove_subtree` 重复扣字节，把祖先 size 压到 0 → 进入前先查 `alive`。
- 空关键词语义（顺带修正）：引擎内部「无条件」语义是返回全部节点（给 bench/check 用），接口层必须短路成 `total=0`，否则 `/filess/search` 传 `key=[]` 会返回全库——Go 侧是 0。
- 工具：`rust/gen_corpus.py`（确定性造语料）、`rust/watch_test.py`（10 步增量对拍）、`rust/restart_sfsd.sh`（远端重启脚本）。三段一起构成阶段 2 的回归入口。

## 2026-12-09 阶段 3 完成：sfsd 的写路径（create/delete/deleteInvalid/exportInvalid/openUrl）+ 删除历史

- 交付：`rust/src/server/history.rs`（内存待提交缓冲 + 后台线程每 100ms 刷盘，3s 静默或 2000 条即提交，语义对齐 `main/file_history.go:26-41`）、`rust/src/server/api_write.rs`（5 条写路由）、`index.rs` 的 `record_removal`/`reconcile_reasoned`/`remove_subtree` 记账、`watch.rs` 的删除原因三态登记（`deleted`/`moved_out`/`reconcile`）、`cache.rs` 的 `invalidate_by_new_file`、`mod.rs` 新增 4 条路由 + 03:00 按 `historyRetentionDays` 清理线程。
- 对拍（`/opt/sfs-run/s3.sh` 串行跑 Go 9102 与 Rust 9102、各自独立 tmpfs 根、18 个用例文件、`s3cmp.py` 做语义归一后比对）：**18 个用例里 17 个语义完全一致**，唯一差异是 `list` 的 `scanned` 计数（Go 2 / Rust 1）——Go 的 `scanned` 把「已从索引删除、但仍残留在父节点 `TreeMap` 子表里的幽灵项」也算一次（`main/file_tree.go:135` 计数在 `Nodes[childID]` 存在性检查之前）；Rust 删除时就解链，只数存活项。属诊断计数器口径差异，保留 Rust 行为。
- 夹具覆盖：删单文件（`reason=deleted`）、`rm -rf` 目录、`mv` 出监控区、`create` 5 个非法名（实际存 3 个）、空列表/纯符号、`exportInvalid`（附件头 + 文件名）、`list` 找 invalid id、`openUrl`、删不存在路径、`deleteInvalid` 不存在/存在、未来时间窗、相对路径、`limit=1` 游标、`start/end+reason` 过滤、非法 `reason=bogus`（Go 原样回显、结果 0）。
- 对拍修掉的两个真 bug（都是 Rust 侧）：
  1. **删除历史重复记账**：`Service::reconcile` 遍历 `first_child`/`next_sibling` 链时没查 `alive`，已删节点仍挂在链上，每轮对账再记一次历史（Go 3 行、Rust 6 行）。修法：`rust/src/server/index.rs:366` 加 `if e.store.alive[c as usize] && !seen.contains(n)`。
  2. **缺挂载门禁**：Go 的 `isMountReady`（`main/file_watcher.go:41`：向上找 `/proc/mounts` 里最近的挂载点，退到 `/` 就算「盘没挂」）会让未挂载的 root **完全不进索引**；Rust 原实现会把未挂载的 root 当空目录扫，等于「自动挂载没起来 → 索引被清空」。修法：`serve()` 建库前 partition 出 `ready_roots`/`pending_roots`，加上 `spawn_mount_sampler`（周期 `mountCheckInterval`，默认 60s）发现挂上后 `adopt_root` + `watch::spawn_for(only)` 补挂 inotify。
- Go 侧环境事实（复现对拍要用）：端口硬编码 `:9102`（`main/main.go:548`）；只读 **CWD 下的 `go.yaml`**（`:95`，无 `-c` 参数）；登录 `POST /filess/login` body 是 `{"name","pwd"}`，鉴权头是 **`token`**（`:140`，用 `x-token` 得到裸 401）；VM 的 go 1.24.4 追不上 `go.mod` 的 1.26 且 `GOTOOLCHAIN` 下载被墙，改 Windows `GOOS=linux CGO_ENABLED=0 GOFLAGS=-mod=vendor go build` 交叉编译（依赖 `ncruces/go-sqlite3` 是纯 Go wasm，无 cgo），scp 后必须 `chmod +x`。
- 已验证：删除历史跨重启保留（`sfsd` 重启后 `/filess/history` 仍能查到 `a.txt`）；挂载门禁端到端可用（未挂载根→`0 个根目录`，挂上后 2s 内（`mountCheckInterval`）自动接上并补挂 inotify）。未验：`moved_out` 用例两边都为 0 行（Go 同样没触发，`mv` 出监控区被当成 `deleted`）。

## 2026-12-09 阶段 3 收尾：端到端冒烟（`rust/smoke.py`，30 条断言全绿）

- 背景：阶段 3 之前只有「与 Go 逐用例对拍」，没有「真实数据上把所有路由走一遍」。冒烟补上这一层：一台 tmpfs 根（5 个文件 / 3 个目录）+ 一份最小 `go.yaml`，起 `sfsd` 后按真实客户端顺序打：login → search（4 组）→ list（3 组）→ digest → changed → create → exportInvalid → 删前搜 → delete（落盘 + 索引 + 历史）→ history（含游标）→ deleteInvalid（成功 / 不存在 404）→ openUrl → 首页 → 静态文件 → 无 token 401 → 未索引路径 404。VM 上 **30/30 PASS**。
- **排查中发现的两个真 bug（`invalid` 与静态目录）**：
  1. `list`/`search` 的 `invalid` 恒 `false`：`rust/src/server/api.rs` 两处硬编码 `false`，阶段 3 已有 `svc.invalid` 集合却没用上。修法：`index.rs` 新增 `invalid_snapshot()`，两个入口各取一次快照后 `inv.contains(&id)`。
  2. 静态目录不存在时静默 404：Go 用 `embed.FS` 把前端编进二进制（`main/main.go:469` 起 `/static/*filepath` 从 embed 读，配置里没有 `staticDir`），Rust 从磁盘读 `static_dir`。修法：`mod.rs` 启动时检查 `static_dir/index.html` 存在，缺失则明确警告「/ 与 /static/* 会 404；请改 yaml 的 static_dir」。**部署时 yaml 的 `static_dir` 必须指到真实前端目录**（仓库里是 `main/static`，拷到 VM 后指过去即可）。
- **一条排查教训（自己造的假 bug）**：冒烟第一轮 `history` 返回空，我先判成「3 秒静默刷盘 vs 4 秒 sleep 的时序竞态」——实际是我批量 `sed` 时把 history 的 `items` 一并替换成了 `results`。两个入口的 data 字段本来就**不同名**：`/filess/search` 是 `results`（`main/file_search.go:28`），`/filess/history` 是 `items`（`main/file_history.go` 的 `HistoryRes`）。改成轮询等落盘（最多 10s、0.5s 一次）后一次通过；轮询仍然保留，因为刷盘确实是异步的。
- 冒烟同时把「不传参数的怪癖」固定成断言：`/filess/search` 不传 `limit`（=0）时 Go 走 `paginate` 的 `limit <= 0` 分支（`main/file_index.go:605`），回 `total=0, offset=真实总数, results=[]`；Rust 逐字复刻。
- 交付：`rust/smoke.py`（`python3 smoke.py <base> <root>`）。回归入口现在是三段：`s3.sh`+`s3cmp.py`（写路径语义对拍）、`gen_corpus.py`+`cmp_api.py`（读路径集合对拍）、`smoke.py`（端到端冒烟）。

## 2026-12-10 阶段 2/3 接口层平替完成 + 稳定性测试（soak）第一轮结论与待办

**结论**：读、写两路语义已与 Go 对齐（18 用例对拍 + 冒烟 30/30），性能全面达线；2 小时连续读写 soak **零崩溃零错误**（828184 请求、错误 0），但 **RSS 154MB → 256MB**，结构性主因是墓碑槽位永不回收，另有约 4–12KB/次删除 的增长点未定位。

### 稳定事实（2.00 小时，2026-12-10 00:03–02:03，202k 语料，1 写 4 读 + inotify churn）

| 指标 | 起 | 终 |
|---|---|---|
| RSS | 153MB | 255MB（峰 255） |
| 线程 | 12 | 12 |
| fd | 14 | 12（全程 8–18 摆动） |
| 请求数 / 错误 | 0 / 0 | 828184 / **0** |
| p95 延迟 | 52ms | 92ms |
| 历史表行数 | 0 | 24284 |

- **斜率在减速，不是无界泄漏**：0–60min 46 MB/小时、60–120min 12.6 MB/小时、105–120min 4.3 MB/小时；`VmData 267MB > VmRSS 240MB`（27MB 映射未触达）指向分配器碎片。
- **墓碑不回收（结构性）**：`rust/src/node.rs:71 pub fn remove` 只把 `alive[id]=false`，`rust/src/node.rs:43 pub fn push` 永远 `id = alive.len()` 追加 —— 删掉的节点永久占位。三条「重建」路径都不处理墓碑：`rust/src/ngram.rs:372 needs_compact()` 阈值 `delta_ids > 4_000_000`（只合并倒排增量层，按 3.5 次插入/秒要 13 天才触发）、`rebuild_sort_arrays` 只重排排序数组、`rebuild_all` 只在启动/挂载接管时整库重扫。真实场景里「删掉一个 100 万节点子树」的 100 万槽位永远留着。
- **量级对不上**：24284 个新节点 × ~70B 只该涨 1.7MB，实测涨 102MB —— 每删一次约 4–12KB 未释放，第二个增长点未定位。
- **三个测试侧坑（脚本三轮才有效，不是服务的错）**：① `/filess/login` 的 `data` 直接是 JWT 字符串不是对象；② 信封是 `{"data","message","status"}` 没有 `code`，按 `code` 判成功会误报 82% 错误率；③ `--churn` 默认路径落在被索引 root 之外，inotify 看不见，删的是「索引里不存在的路径」，脚本空转 35 分钟（服务回 200 但不落历史）。
- **顺带暴露未对拍行为**：删一个还没进索引的路径，Rust 回 `{"message":"删除成功","status":200}` 且不记历史；Go 侧语义未验证。

### 部署约束（必须写进运维文档）

1. **root 必须是挂载点**：Go `isMountReady`（`main/file_watcher.go:38` 起读 `/proc/mounts`，`/` 本身不算）与 Rust `rust/src/server/mount.rs` 同语义；root 落在系统盘（非独立挂载）时两边都**静默不索引**（0 个根目录、无告警）。VM 上可用 `mount --bind 自己 自己` 过门禁。
2. **静态目录**：Go 把前端用 `embed.FS` 编进二进制（`main/main.go:469`），Rust 从磁盘读 `static_dir`；目录不存在则 `/` 与 `/static/*` 404（启动打警告）。部署时 yaml 的 `static_dir` 必须指到真实前端目录。

### 待办（按优先级）

1. **隔离实验**证明那 102MB 是碎片还是泄漏：4 组 × 1000 次「建→可见→删」对照 —— 换新名字 / 复用同一名字 / `historyEnabled=false` / `--no-watch`。
2. **墓碑回收**，二选一：(a) 墓碑 > 存活 20% 触发 `rebuild_all`（成本 1.6s/202k、约 8s/1M，重建瞬间 p99 冲高）；(b) `remove` 进 free list、`push` 复用槽位（代价：id 不再单调，需确认缓存与排序数组都按 id 而非序号索引）。
3. 对拍 Go「删未索引路径」的语义（回包、是否记历史）。
4. 跑 `rust/kill9.py`（`kill -9` 打在 3s 刷盘窗口里，查 `PRAGMA integrity_check`、重复行、重启可读；表名 `deleted_items`）与 `rust/conc_rw.py`（6 读 2 写，断言「删后 200ms 内必须搜不到」）。

- 交付：`rust/smoke.py`（端到端 30 断言）、`rust/soak.py`（长跑采样 + 斜率结论）、`rust/kill9.py`、`rust/conc_rw.py`（后两个已写未跑）。回归现在是四段：`s3.sh`+`s3cmp.py`、`gen_corpus.py`+`cmp_api.py`、`smoke.py`、`soak.py`。
- 提交：`6141ed2`（冒烟 + invalid 恒 false 与静态目录静默 404 修复）。


