# 引擎性能路线图（单线程与大规模并行）

记录当前仍开放的性能优化方向、已验证的约束与已证伪的路线。已落地项留在 Git 历史与 [`bench-baseline.md`](bench-baseline.md)，不再重复列举。

> **拍板前提**：引擎尚未正式发布，允许在有实测收益且经评审/bump `ENGINE_VER` 的前提下调整内部布局与校验和；所有优化不得违反 I1–I7 确定性不变量与断层线约束。

## 一、单线程内核后续待办（第一轮已压下 1.55×–3.50×，余项留后）

- **`run_tasks` 零拷贝执行与空插值跳过**：`ecl_tasks_256`（12.9 µs）大头已集中在活任务执行前的 448 B `Task` 拷出/拷回（256×896 B/帧）及 `tasks.interps[i].tick()` 无条件扫 12 个空插值槽（208 B/任务）。后续可让 `exec` 直接在 `TaskPool` 内原地运行（仅 `OP_SPAWN`/`OP_KILL_CHILDREN`/建弹派任务分离借用），并为 `InterpSlots` 维护轻量活跃位或按需 tick。
- **`shooter_ring` 稀疏死弹清理**：持续高频出界导致大量部分存活字内残留已死槽越界坐标，触发 `cleanup` 的 8 字节扫描（当前 18.96 µs）。可在 `free_index` 或清理时清零/重置死槽特征值（注意会影响全槽校验和，须评估是否值得 bump `ENGINE_VER`）或按位图直接遮蔽。
- **`xform_2048`（`POLAR_FX`）积分热路径**：当前 15.52 µs 集中在逐弹 `sincos` 查表与 `Fx::mul`，可评估按块批量更新 `angle`/`speed` 与循环展开以进一步隐藏查表延迟。
- **道中卡每帧脚本轮询（内容 + 新内建）**：道中卡每帧用 ECL 轮询出界与手动积分速度仍推高指令数，需结合具体卡池评估「进场后出界即删」标志等原生能力。
- **`enemy_cart_256` 笛卡尔极坐标回填**：满编 256 敌约 20.6 µs（每敌 `isqrt` + 16 轮 CORDIC `atan2`），真实场景极少满编，低优先级。

## 二、大规模并行效率待办（下一阶段主攻）

- **消除 `VecEnv` 每步堆分配与 CSR 二次搬运**（`crates/stg-rl/src/vec_env.rs`）：
  - 去掉每步构造的 `Vec<Work>`（`prep` 31–72 µs）与 `compact` 里的 4 个切片 `Vec`（`splt` 16–40 µs）。
  - 合并两次 `pool.install`；`total_items == 0` 跳过道具并行循环；低总量场景直接串行拷贝，解决 `default` 16 核 `scat` 反涨至 154.5 µs 的问题。
  - 评估两趟直写 CSR（先计数+前缀和，再并行直接编码进目标缓冲），消除 `dense 9` 上 18.5%（627 µs）的 31 MiB 二次搬运与每 slot 暂存区。
- **高频 `reset` 的 1.28 MiB `copy_into` 带宽墙**：`default` 16 核下 `w_rst` 暴涨 4.1×（0.56 → 2.28 µs），将 `VecEnv` 效率拉低至 41.7%（纯核心为 92.1%）。需评估按脏池/高水位增量复位（保证与全量 `copy_into` + `reseed` 逐位等价）或稀疏清零。
- **跨 NUMA Worker First-Touch 初始化**：`VecEnv::new` 在主线程集中分配全部 `Slot`（2048 env ≈ 2.57 GiB），跨双路时 32 核效率从 57.3% 跌至 33.2%；需在专属线程池内并行构造各 `Slot` 并在跨路场景配合亲和策略。
- **标量输出缓冲 False Sharing**：`done`/`frame`/`phase`/`*_count` 按 4 B 紧邻排列，16+ 线程并发写相邻 env 易引发缓存行乒乓（可按连续块分片写缓解）。
- **RL 专用紧凑观测缓冲（跨三仓，需先出 spec）**：训练侧仅消费 `player`、`bullets(x,y,vx,vy,r)`、`enemies(x,y,hit_w,boss,vx,vy)` 与激光几何，跳过 Tier 0 字节布局与未消费派生字段（`speed`/`angle`/`items`）可同步压低 Rust 编码与 GPU H2D/解码成本。

## 三、已验证的运维约束与死胡同（避免重复踩坑）

- **单插槽运行**：跨双路 NUMA 节点跑大规模 `VecEnv` 会显著拉低每核效率；实测时应明确区分单插槽（`taskset` 钉在同一 NUMA node）与跨插槽扩展曲线。
- **线程数不超过物理核 / cgroup 配额**：超配 rayon 线程会导致自旋/上下文切换反降吞吐。
- **已测无收益 / 反退化**：
  - `run_tasks` 中仅就地读 `wait` 而仍对活跃任务做 448 B 拷贝对满活 `ecl_tasks_256` 无收益（需彻底消除活跃任务拷贝）。
  - `cleanup` 中用 `mask |= (cand as u64) << k` 变长移位打包会直接破坏 LLVM 自动向量化（退化 ~4×），须改用 `[u8; 64]` 字节数组 + 8 字节打包检测。
  - 仅开启 fat LTO + `codegen-units=1` + `target-cpu=native` 在旧标量循环上收益在噪声内（后续可结合新向量化循环重新评估 `target-cpu`）。
