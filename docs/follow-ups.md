# 技术债与待办清单

仅保留**当前仍开放**的技术债、已知设计边界与明确延后的扩展点；条目不自动成为本轮需求，动到对应模块前请先核对现状。已销项与早期追记见[历史追记](archive/follow-ups-history.md)或 Git 历史（不再在本文保留墓碑）。

---

## A. 有触发条件的（动到对应模块前先核对）

- **A3. `new_game_at` 硬绑内建 `TABLES_V0`**：触发点 = owned 表消费者（mod/外置表加载）出现时，补 tables 参数化姊妹入口并由 `new_game` 链式委托。
- **A4. 背景 STD 式 mini-VM**：表现锚点四字段契约已落地；表现层背景脚本解释器待真做背景演出时在 Godot 侧落地（按 `bg_phase` 分段，`local_t = frame - bg_phase_frame` 无状态寻位，见 `specs/2026-07-25-game-flow-midstart-design.md` §7）。
- **A6. Godot PCK 导出 `.ecl` 过滤**：`.ecl` 非 Godot 注册资源，首次 `godot --export` 时须在 `export_presets.cfg` 显式添加 `*.ecl` 的 `include_filter`。
- **A7. 宿主读档 UI/入口**：`bridge.rs` 已有 `load_state`/`save_state`，`main.gd` 尚无读档菜单；接入后直接复用 `_sync_anchors()` 同步 HUD/背景电平。
- **A9. 演出打磨小件四项**：`REQ_SPELL_RESULT` 缺 bonus 飘字；`REQ_BGM` 缺日志行；`hud.gd::refresh` 在 `p.is_empty()` 早退时未清空 boss 条/符卡行；`hud.gd` 横幅无自动换行/右栏防重叠。触发点 = 内容与美术期。

## B. 测试与覆盖缺口

- **B3. 多自机 graze 位隔离**：`players[1]` 恒 `LIFE_ABSENT`，待 co-op 出场机制就位后补测。
- **B5. 碰撞边界相等（`d2 == sum²`）**：精确 i64 Q32.32 整数比较，低优先级。
- **B7. 互斥 `debug_assert` 缺少 `#[should_panic]` 覆盖**：若需押运，可效仿 `phase_guard` 用 `pub(crate)` 构造违规 `flags` 触发。
- **B13. 道具近距磁吸 v0 自机选择**：当前取升序首个圈内自机（非最近），PoC 磁吸与近距圈优先级未定；随 B3 在 co-op 前统一裁定。
- **B15. `storm_short_gate` 单测偏慢**：debug 下约 10 s；若拖慢 CI，可减帧或拆轻量常开 + `#[ignore]` 全量版。
- **B16. 符卡机构余项**：① 脚本读自机资源 syscall（花式收卡条件需要时补）；③ ZUN 分段衰减曲线（v1 为线性）；④ `hp_break` 中 `ENEMY_DYING` 分支仅作 `threshold < 0` 防御保留。
- **B21. `mark` 自动补偿 `visited` 粒度**：`walk_mark_scan` 按全局 `visited` 防环，若同一 `sub` 在 `main` 顶层被同步调用两次且中间插有锚点声明，第二次调用不会重展。真实脚本出现该写法时改按调用路径防环。
- **B24. Godot 冒烟 `enemy_seen` 不区分杂兵与 boss**：若清空杂兵波次但保留 boss，boss 出生坐标仍可令断言通过。下次收紧冒烟时可加 `|ox| > 40` 或敌数 `> 1` 判据。
- **B28. 擦弹特效事件口径**：高频擦弹若逐条发会撑爆 `EVENTS_CAP=512`。演出需要时再定：每自机每帧聚合一条，或壳侧对 `graze` 计数差分。

## C. 代码整洁（低优先，顺手处理）

- **C1 / C4**：`world/settle.rs` 两处敌存活门禁 2 行重复、`push_hit`/`push_event` 6 行结构重复；第三个调用点出现时再抽。
- **C2 / C5 / C8**：`OOB_MARGIN` 仅 `cleanup.rs` 消费；部分 `integrate`/`cleanup` 跨相位单测仍在 `world.rs`；`slot`/`xf_bullet` 测试助手在三处复制，可归拢进 `world::test_support`。
- **C7. 参数校验严格度不对称**：`STEP args[1]` 高 8 位保留位未强制为 0；`WAIT_SIGNAL`/`BOUNCE_ARM` 坏参延至 fire 才拒；`appearance` 越界 Fault 而 `item_type` 越界静默 NULL；`batch` 负计数钳零而 `xform_cnt` 负值 Fault。下次统一接口口径时再裁。
- **C10. 自机 homing 弹预留**：`Shooter.flags` bit0 已预留；实现前需拍板转向率走全局常量还是 `ShotPool` 新增字段。
- **C11. `WorldTables` 资产管线余项**：① `WorldTables::from_bytes` 直接 `Vec::with_capacity(count)`，加载不可信 mod `.bin` 前须按剩余缓冲长度封顶防 OOM；② `EclImage` 离线二进制格式、表内自带符号段（乙案）、表文本 DSL、多角色/多道具表均留待 modding 需求出现。
- **C12. ECL VM 后续小件**：`spawn_task_now`、帧相对寻址（可重入 `sub`）、`vm.rs` 顶部 `#![allow(dead_code)]` 与 `KILL_CHILDREN` 全槽扫描、敌 appearance 表、候补 syscall（`last_status` / `attract_all_items`）。
- **C13 / C14. `.ecl` 语言与编译器余项**：时间标签 `+N:` 糖、`jnz` 指令；parser 缺递归深度护栏、链式比较左结合未钉、`@70000` wait 越界测试、`i32::MIN` 字面量拼写。
- **C17. `stg-godot` 桥壳打磨**：生产面残留 `ping()`；`new_game_at` 装备参数若继续增多可改为 Dictionary。
- **C22. `tables.rs::validate` 的 `TABLE_SYMBOLS` 空循环**：`consts.rs` ② 段清空后该 join 校验当前空转；保留机制，未来新增表符号时须补回正/负单测。

## D. 设计边界与已知限制

- **D3. 金向量导演补敌逻辑**：`slots.iter().skip(alive)` 按数量跳槽，诊断场景可接受；复用到位置敏感场景前需改为找空槽。
- **D7 / D15. 池 generation 回绕 ABA**：池内 `generation: u16` 周期 65536；脚本打包敌号只带低 15 位（周期 32768，为 `-1` 哨兵腾符号位）；弹/道具创建返回值仍是裸 index（尚无脚本读口）。若 RL 超长局或新增弹/道具读口触达边界，需扩容或打包 generation。
- **D10. `XformSlot` 空格校验只在编译期**：`OP_SET_SPRITE`/`SHAPE`/`COLOR` 运行期只防除零与溢出，不查 `appearances[..].valid`；若未来允许直接反序列化二进制 `XformSlot`，须补运行期校验。
- **D12. 击杀加分硬编码给自机 0**：`kill_enemy` 与 `SYS_ADD_SCORE` 均记给 `players[0]`；co-op 上线前与 B3/B13/F25 一并定案。
- **D13. 随机 aimmode（ZUN 6/7/8）不做**：消耗世界 RNG 会直接进入校验和契约；真有符卡需要时单出 spec 钉死抽取顺序并 bump `ENGINE_VER`。
- **D14. `sh_fire` 与 `create_bullets_batch` 两处口径差异**：① 弹池满时 `batch` 批量补计剩余 `pool_full`，`sh_fire` 仅计 1；② 校验先后序相反（退化网格 vs appearance）。均影响校验和，勿顺手对齐；改动须过评审并 bump `ENGINE_VER`。
- **D16. 敌人运动动词非目标**：高阶轨迹（圆/椭圆/贝塞尔）、敌人连续加速度/角速度、`moveEnm`/`moveRand`/`moveLimit`、句柄版 `enemy_speed(e)`/`enemy_angle(e)` 均未立项。
- **D17. `vel_touched` 维护约束**：目前有 5 个写点（`world/motion.rs`）；新增任何位置动词时必须同步清 `vel_touched` 并补仲裁单测。
- **D20. `world_size_sentinel` 对齐 padding 盲区**：`size_of` 无法捕获落入结构体内对齐空隙的新字段；后续可改押字段数或 `SaveBytes` 无 padding 载荷长度。
- **D21. boss 换段与敌人钩子非目标**：`fire`/`sh_task`/`spell_begin` 带参、永久不可锁定标志、单敌双计时器、表层 `kill_children`（须同步清 `main_task`）、`death_script` 通电。
- **D22. 经典机体（Kit::Classic）非目标**：Godot HUD 未适配机体 1；`BombField` 仅圆形；机体 1 暂复用机体 0 数值、无重生入场动画、共用 `STOP_STOCK_MAX`；发弹分派仍按 `character_id` 硬分支（加第 3 机体时迁表）。
- **D23. `stg-rl` 非目标与余项**：训练作业包、`.stglog` 写出、`.stgr` 导出轨迹、async CPU/GPU 重叠、跨死亡 episode、终局前最后帧观测、非 x86_64 Linux/Windows wheel、C 侧按 `OOB_MARGIN` 过滤场外弹、`VecEnv` 每步临时 `Vec<Work>` 分配。
- **D25 / D26. 引擎第二刀遗留小项**：部署侧 `th06nc` 敌人速度仍按 `id` 差分（出生帧/小幅瞬移与引擎 `dx/dy` 有细微差异，含 D15 回绕）；`step_live_bit_rearmed_by_loop` 精度、`validate_code` 二次解码、`SAFE_SYSCALLS` 注释、有偏 fuzz 覆盖跳转、`stop_fx_at` materialize 回归测试。
- **D27. 激光池非目标**：激光擦弹、消激光掉星、曲线激光、时停触碰激光、原点闪光、16 色截面渐变贴图、`hits` 溢出时激光最先被丢、Tier 0 选最近 64 条不区分收缩态、梭形激光外观。

## F. 长期预留与性能/架构记录

- **F1. 嵌入式画像预留**：`stg-core` 唯一 `std` 触点在 `World::new` 堆分配，新增代码勿引入新 `std` 触点；池 cap 为编译期常量，未来可出缩编 profile。
- **F2. 校验和算法（已裁决保 FNV-1a64 冻结）**：无在线逐帧消费者（联机按 K=20 采样摊薄）；仅在 M4 实测采样超预算时再考虑换字宽 mix 并 bump `ENGINE_VER`。
- **F3. `serve` 查看器扩展点**：回放文件逐帧步进（按需扩展）。
- **F4. Godot MultiMesh 前缀上传**：当前每帧整块上传约 480 KB（Godot 暂不支持 undersized buffer）；profiler 指认时再考虑脏检测或等引擎支持。
- **F6. `0xx` syscall 族与 op 号域重叠**：运行期按位置区分无歧义，已由编译期测试押运；仅当再撞到第三处实际麻烦时再考虑整体挪族。
- **F11. `xformdef` 的 `@N` 记号反直觉**：语义为后置延迟，已在手册注明；改语义或改语法均属破坏性变更，留待单独评审。
- **F13. `checksum_report()` 未实现**：D11 承诺的逐字段哈希定位工具；首次需要排查跨平台 desync 时再补。
- **F14. 桥面 `puppets()`/`vanished()` 每帧构造 Dictionary**：profiler 指认时改为复用 Packed 数组。
- **F15–F18. 时间线表现与回放余项**：影子层仅画弹不含敌木偶（F15）；余晖拖尾待美术期（F16）；跳躍快进丢弃中间帧事件为有意口径（F17）；`Boot::Snapshot` 的 `InputLog` 暂不可从头重放、回放头缺脚本源码哈希（F18，练习模式/回放分享前补）。
- **F21–F24. 美术与表现层接入余项**：敌退场残影（F21）；动画时长单一来源双生成（F22）；自机动画帧与 `*_phase`/`*_phase_frame` 命名对齐（F23）；表现层 2× 基准 1280×960（F24，世界坐标不变）。
- **F25. 同帧多自机死亡遡行认领**：`Timeline::advance` 仅认领首条 `EVT_REWIND_REQUESTED`；co-op 前必须改为全量认领。
- **F26. 引擎与 RL 性能路线图**：详单见 [`docs/rl-perf-roadmap.md`](rl-perf-roadmap.md)，当前基线见 [`docs/bench-baseline.md`](bench-baseline.md)。
