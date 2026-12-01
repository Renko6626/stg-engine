# 引擎性能路线图（单线程与大规模并行）

记录当前仍开放的性能优化方向、已验证的约束与已证伪的路线。已落地项留在 Git 历史与 [`bench-baseline.md`](bench-baseline.md)，不再重复列举。

> **拍板前提**：引擎尚未正式发布，允许在有实测收益且经评审/bump `ENGINE_VER` 的前提下调整内部布局与校验和；所有优化不得违反 I1–I7 确定性不变量与断层线约束。

## 一、单线程内核后续待办（第一轮已压下 1.55×–3.50×，余项留后）

- **`run_tasks` 零拷贝执行与空插值跳过**：`ecl_tasks_256`（12.9 µs）大头已集中在活任务执行前的 448 B `Task` 拷出/拷回（256×896 B/帧）及 `tasks.interps[i].tick()` 无条件扫 12 个空插值槽（208 B/任务）。后续可让 `exec` 直接在 `TaskPool` 内原地运行（仅 `OP_SPAWN`/`OP_KILL_CHILDREN`/建弹派任务分离借用），并为 `InterpSlots` 维护轻量活跃位或按需 tick。
- **`shooter_ring` 稀疏死弹清理**：持续高频出界导致大量部分存活字内残留已死槽越界坐标，触发 `cleanup` 的 8 字节扫描（当前 18.96 µs）。可在 `free_index` 或清理时清零/重置死槽特征值（注意会影响全槽校验和，须评估是否值得 bump `ENGINE_VER`）或按位图直接遮蔽。
- **`xform_2048`（`POLAR_FX`）积分热路径**：当前 15.52 µs 集中在逐弹 `sincos` 查表与 `Fx::mul`，可评估按块批量更新 `angle`/`speed` 与循环展开以进一步隐藏查表延迟。
- **道中卡每帧脚本轮询（内容 + 新内建）**：道中卡每帧用 ECL 轮询出界与手动积分速度仍推高指令数，需结合具体卡池评估「进场后出界即删」标志等原生能力。
- **`enemy_cart_256` 笛卡尔极坐标回填**：满编 256 敌约 20.6 µs（每敌 `isqrt` + 16 轮 CORDIC `atan2`），真实场景极少满编，低优先级。

## 二、大规模并行效率与构建后续待办（P1–P4b 已落地）

- **多进程 NUMA 分片部署（突破 `dense` 单路写带宽上限）**：`dense 9` 2048 env 每步需写出 62.5 MiB 到调用方单节点 `buf.bullets`，单进程 32–48 核已撞单路内存控制器 RFO 写带宽墙（~45 GB/s）。双路满载训练应按 NUMA 节点起 2 个独立进程（`numactl --cpunodebind=0 --membind=0` / `1`），让输出张量与 `World` 各自本地化。
- **RL 专用紧凑观测缓冲（跨三仓，需先出 spec）**：训练侧仅消费 `player`、`bullets(x,y,vx,vy,r)`、`enemies(x,y,hit_w,boss,vx,vy)` 与激光几何，跳过 Tier 0 字节布局与未消费派生字段（`speed`/`angle`/`items`）可同步压低 Rust 编码、内存写带宽与 GPU H2D 成本。
- **激光碰撞 / 编码 AABB 预筛与方向缓存**（借鉴 Taisei）：在 `collide_lasers_player` 与 `write_lasers` 的 `seg_box_dist_sq` 前加粗包围盒排除或缓存 `(cos, sin)`，优化激光密集卡（64 条级）。
- **声明式广义运动参数 / 轻量阻尼**（中长期，需 bump `ENGINE_VER`）：参考 Taisei `MoveParams`，若高频非直线弹仅做简单阻尼/渐近变速，内建轻量运动参数可减少 `XformSegPool`（401 KB，上限 2048）压力。
- **`stg-py` 生产训练 wheel 的 `x86-64-v3 + PGO` 发布配方**：
  - 本机已验证 `RUSTFLAGS="-C target-cpu=x86-64-v3"` + `fat-LTO` + LLVM 21 PGO（`rustup component add llvm-tools`，混合采集 `profile core` + `VecEnv default/dense`）可把单核实战卡再压 11%（`game_m15 = 2.43 µs`，`dense_9 = 3.97 µs`）、16 核 `default` 推到 **5.88M env-steps/s（90.9% 效率）**，且 `golden` 逐位不变。不硬编码进全局 `.cargo/config.toml` 以保留跨平台/WASM 兼容，按需在发布 wheel 脚本中启用。

## 三、已验证的运维约束与死胡同（避免重复踩坑）

- **避免盲目 `target-cpu=native`（AVX-512 降频）**：Xeon Ice Lake 上 512-bit 指令虽把纯向量 `dumb_8192` 压到 8.85 µs，但会触发核心降频拖慢实战/VM 卡 25–40%；通用生产统一用 `x86-64-v3`（256-bit AVX2 + BMI2 + 硬件 `popcnt`）。
- **单插槽 vs 跨插槽**：单插槽（`taskset` 钉在同一 NUMA node）可轻松跑出 ~91% 并行效率；跨插槽大批量运行靠 `VecEnv::new` Worker First-Touch + `run_local_first` 已消除 48 核崩塌（`default` 48T 达 8.17M/s），但超密弹输出张量仍受单节点分配限制。
- **线程数不超过物理核 / cgroup 配额**：超配 rayon 线程会导致自旋/上下文切换反降吞吐。
- **已测无收益 / 反退化**：
  - `run_tasks` 中仅就地读 `wait` 而仍对活跃任务做 448 B 拷贝对满活 `ecl_tasks_256` 无收益（需彻底消除活跃任务拷贝）。
  - `cleanup` 中用 `mask |= (cand as u64) << k` 变长移位打包会直接破坏 LLVM 自动向量化（退化 ~4×），须改用 `[u8; 64]` 字节数组 + 8 字节打包检测。
  - 纯刚性静态分片（无偷工的 `pool.broadcast`）在共享宿主机核心被抢占时会出现木桶长尾；保留 `run_local_first` 每桶 4 微片邻近偷工即可兼顾 NUMA 本地性与抗抢占。
