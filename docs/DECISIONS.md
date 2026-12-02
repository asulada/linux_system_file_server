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
