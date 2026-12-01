//! 批量 env（spec §3.1 / §7）：专属 rayon 池、不相交 `&mut` 切片并行、CSR 压实。
//!
//! 观测写入按 env 分片并行（每 env 写自己的 `Slot` 暂存区与调用方缓冲中自己那一段）。
//!
//! **偏离 spec §7 的说明（2026-09-15，控制者裁定）**：spec §7 原写「CSR 单线程压实」，
//! 故把 `compact` 拆成两阶段：这是**结构性移除最坏 `O(N*cap)` 的串行段**；在默认 rl-bench
//! （每 env ~12.5 弹）下测不出收益，弹满 `cap` 的密弹 workload 才兑现。吞吐平台的实际主因
//! 是**已修复的 `BootCache` 锁**（锁内 alloc+copy 串行化 reset），见 `docs/bench-baseline.md`。
//!
//! 1. **串行前缀和**：按 env 索引序累计 `nb/ni` 并写入 `*_offsets`——这是唯一决定
//!    「哪个 env 的行落在哪个 CSR 区间」的地方，只依赖各 `Slot` 的数据，与线程数/调度无关；
//! 2. **并行 scatter**：用 `split_at_mut` 链把目标缓冲按 offsets 切成 N 个**互不相交**的片，
//!    与各 `Slot` 的暂存区一一配对后，在专属池里 `copy_from_slice`。
//!
//! 确定性依据：目标区间由阶段 1 的串行前缀和冻结，各分片按 env 索引序一一对应、互不重叠，
//! 故最终字节只由 env 索引序决定 ⇒ 与线程数、调度无关。
//! `tests/vec_env.rs::deterministic_across_thread_counts`（1 vs 8 线程逐步 digest）与
//! `compacted_rows_match_direct_encode`（压实字节 vs 直接编码）共同押运这一点。
//!
//! 断层线以上（`stg-rl`）：允许 rayon / 浮点。`Env` 的随机性全部来自 `episode_seed`，
//! 多线程不引入任何共享可变状态。

use crate::encode::{self, BulletStats};
use crate::env::{BootCache, EVENTS, Env, EnvConfig, validate};
use crate::layout::{ENEMIES, ENEMIES_CAP, ITEMS_CAP, LASERS, LASERS_CAP};
use crate::profile::{BatchProfile, ObservationProfile, WorkProfile, elapsed, start};
use rayon::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use stg_core::math::Fx;

/// `buffer_sizes` 的各字段长度（调用方按此分配，`check` 逐字段核对）。
pub struct BufferSizes {
    pub frame: usize,
    pub phase: usize,
    pub player: usize,
    pub enemies: usize,
    pub enemies_count: usize,
    pub bullets: usize,
    pub bullets_offsets: usize,
    pub items: usize,
    pub items_offsets: usize,
    pub lasers: usize,
    pub lasers_count: usize,
    pub bullets_total: usize,
    pub bullets_dropped: usize,
    pub events: usize,
    pub done: usize,
    pub ep_frames: usize,
    pub warmup_retries: usize,
    pub start_index: usize,
}

/// 各缓冲应分配的长度（spec §3.1）。`bullets` 按 `cap`，`items` 恒 `ITEMS_CAP`，
/// `enemies`/`lasers` 恒各自 `*_CAP` 的定长行区。
pub fn buffer_sizes(n: usize, cap: usize) -> BufferSizes {
    BufferSizes {
        frame: n,
        phase: n,
        player: n * 36,
        enemies: n * ENEMIES_CAP * ENEMIES.stride,
        enemies_count: n,
        bullets: n * cap * 30,
        bullets_offsets: n + 1,
        items: n * ITEMS_CAP * 18,
        items_offsets: n + 1,
        lasers: n * LASERS_CAP * LASERS.stride,
        lasers_count: n,
        bullets_total: n,
        bullets_dropped: n,
        events: n * EVENTS,
        done: n,
        ep_frames: n,
        warmup_retries: n,
        start_index: n,
    }
}

/// 调用方持有的扁平缓冲视图（一轮 `reset`/`step` 写满；字段名即 `BufferSizes`）。
pub struct BufferSet<'a> {
    pub frame: &'a mut [u32],
    pub phase: &'a mut [u32],
    pub player: &'a mut [u8],
    pub enemies: &'a mut [u8],
    pub enemies_count: &'a mut [i32],
    pub bullets: &'a mut [u8],
    pub bullets_offsets: &'a mut [i32],
    pub items: &'a mut [u8],
    pub items_offsets: &'a mut [i32],
    pub lasers: &'a mut [u8],
    pub lasers_count: &'a mut [i32],
    pub bullets_total: &'a mut [i32],
    pub bullets_dropped: &'a mut [i32],
    pub events: &'a mut [i32],
    pub done: &'a mut [u8],
    pub ep_frames: &'a mut [i32],
    pub warmup_retries: &'a mut [i32],
    pub start_index: &'a mut [i32],
}

/// Rust 侧自持的扁平缓冲（harness `rl-bench` 与测试共用；Python 侧由 `stg_rl.alloc_buffers` 分配）。
/// 字段即 [`BufferSizes`]，按 [`buffer_sizes`] 分配，[`OwnedBuffers::view`] 借成 [`BufferSet`]。
pub struct OwnedBuffers {
    pub frame: Vec<u32>,
    pub phase: Vec<u32>,
    pub player: Vec<u8>,
    pub enemies: Vec<u8>,
    pub enemies_count: Vec<i32>,
    pub bullets: Vec<u8>,
    pub bullets_offsets: Vec<i32>,
    pub items: Vec<u8>,
    pub items_offsets: Vec<i32>,
    pub lasers: Vec<u8>,
    pub lasers_count: Vec<i32>,
    pub bullets_total: Vec<i32>,
    pub bullets_dropped: Vec<i32>,
    pub events: Vec<i32>,
    pub done: Vec<u8>,
    pub ep_frames: Vec<i32>,
    pub warmup_retries: Vec<i32>,
    pub start_index: Vec<i32>,
}

impl OwnedBuffers {
    pub fn new(num_envs: usize, bullets_cap: usize) -> OwnedBuffers {
        let s = buffer_sizes(num_envs, bullets_cap);
        OwnedBuffers {
            frame: vec![0; s.frame],
            phase: vec![0; s.phase],
            player: vec![0; s.player],
            enemies: vec![0; s.enemies],
            enemies_count: vec![0; s.enemies_count],
            bullets: vec![0; s.bullets],
            bullets_offsets: vec![0; s.bullets_offsets],
            items: vec![0; s.items],
            items_offsets: vec![0; s.items_offsets],
            lasers: vec![0; s.lasers],
            lasers_count: vec![0; s.lasers_count],
            bullets_total: vec![0; s.bullets_total],
            bullets_dropped: vec![0; s.bullets_dropped],
            events: vec![0; s.events],
            done: vec![0; s.done],
            ep_frames: vec![0; s.ep_frames],
            warmup_retries: vec![0; s.warmup_retries],
            start_index: vec![0; s.start_index],
        }
    }

    pub fn view(&mut self) -> BufferSet<'_> {
        BufferSet {
            frame: &mut self.frame,
            phase: &mut self.phase,
            player: &mut self.player,
            enemies: &mut self.enemies,
            enemies_count: &mut self.enemies_count,
            bullets: &mut self.bullets,
            bullets_offsets: &mut self.bullets_offsets,
            items: &mut self.items,
            items_offsets: &mut self.items_offsets,
            lasers: &mut self.lasers,
            lasers_count: &mut self.lasers_count,
            bullets_total: &mut self.bullets_total,
            bullets_dropped: &mut self.bullets_dropped,
            events: &mut self.events,
            done: &mut self.done,
            ep_frames: &mut self.ep_frames,
            warmup_retries: &mut self.warmup_retries,
            start_index: &mut self.start_index,
        }
    }
}

/// 单 env 的私有状态：世界 + 选弹/派生量记忆（CSR 行直接写入调用方缓冲，无中间拷贝缓冲）。
struct Slot {
    env: Env,
    active: bool,
    entities_dirty: bool,
    sel: encode::BulletScratch,
    nb: usize,
    ni: usize,
    profile: WorkProfile,
}

/// 并行工作项：一个 env 与它在调用方缓冲中独占的各段。
struct Work<'a> {
    slot: &'a mut Slot,
    player: &'a mut [u8],
    enemies: &'a mut [u8],
    enemies_count: &'a mut i32,
    lasers: &'a mut [u8],
    lasers_count: &'a mut i32,
    frame: &'a mut u32,
    phase: &'a mut u32,
    bullets_total: &'a mut i32,
    bullets_dropped: &'a mut i32,
    events: &'a mut [i32],
    done: &'a mut u8,
    ep_frames: &'a mut i32,
    warmup_retries: &'a mut i32,
    start_index: &'a mut i32,
}

/// 批量 env：专属 rayon 池 + N 个独立 `Env`（spec §7）。
///
/// 并行迭代一律用 rayon 默认的自适应切分，**不要**设 `with_min_len(n / threads)`：rayon 只在
/// 半块仍 ≥ min_len 时才对半分，块数因此是 2 的幂——2048 env / 28 线程只切出 16 块，12 个线程
/// 干等；也没有富余的块给偷工，一个 env 恰好自动 reset（约 1 ms，普通一步约 10 µs）就拖住整步。
/// 去掉之后 28 线程下批量 step 快约一倍（2026-09-24 实测，见 docs/bench-baseline.md）。
pub struct VecEnv {
    slots: Vec<Slot>,
    pool: rayon::ThreadPool,
    cap: usize,
    n_starts: usize,
}

impl VecEnv {
    /// 构造：`validate` 配置 + 建 N 个 env（各自 `reset`）+ 专属线程池。
    ///
    /// 所有 env 共享一份 `Arc<EnvConfig>` 与一份 `Arc<BootCache>`（开机模板缓存）。
    pub fn new(cfg: EnvConfig, num_envs: usize, threads: usize) -> Result<VecEnv, String> {
        Self::new_with_fixed_starts(cfg, num_envs, threads, None)
    }

    /// Fixed starts use independent local slot indices per start, matching separate VecEnvs.
    /// Every automatic or explicit reset retains the assigned start.
    pub fn new_with_fixed_starts(
        cfg: EnvConfig,
        num_envs: usize,
        threads: usize,
        fixed_start_indices: Option<&[usize]>,
    ) -> Result<VecEnv, String> {
        validate(&cfg)?;
        if num_envs == 0 {
            return Err("num_envs 必须 > 0".to_string());
        }
        if threads == 0 {
            return Err("threads 必须 > 0".to_string());
        }
        let cap = cfg.bullets_cap;
        let n_starts = cfg.starts.len();
        if let Some(indices) = fixed_start_indices
            && (indices.len() != num_envs || indices.iter().any(|&i| i >= n_starts))
        {
            return Err(
                "fixed_start_indices must contain one valid start index per env".to_string(),
            );
        }
        let cfg = Arc::new(cfg);
        let cache = Arc::new(BootCache::new());
        let mut local_indices = vec![0u32; n_starts];
        let specs: Vec<(Option<usize>, u32)> = (0..num_envs)
            .map(|i| {
                let start = fixed_start_indices.map(|indices| indices[i]);
                let seed_index = match start {
                    Some(start) => {
                        let index = local_indices[start];
                        local_indices[start] += 1;
                        index
                    }
                    None => i as u32,
                };
                (start, seed_index)
            })
            .collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("stg-rl-{i}"))
            .build()
            .map_err(|e| format!("rayon 线程池创建失败: {e}"))?;
        // Worker-local first-touch: each Rayon thread allocates and initializes its own
        // contiguous shard of Box<World> + BulletScratch on its local NUMA node.
        let mut shards: Vec<(usize, Vec<Slot>)> = pool.broadcast(|ctx| {
            let tid = ctx.index();
            let lo = tid * num_envs / threads;
            let hi = (tid + 1) * num_envs / threads;
            let shard = specs[lo..hi]
                .iter()
                .map(|&(start, seed_index)| Slot {
                    env: Env::new_with_start(cfg.clone(), seed_index, cache.clone(), start),
                    active: true,
                    entities_dirty: false,
                    sel: encode::BulletScratch::new(),
                    nb: 0,
                    ni: 0,
                    profile: WorkProfile::default(),
                })
                .collect();
            (tid, shard)
        });
        shards.sort_unstable_by_key(|(tid, _)| *tid);
        let mut slots = Vec::with_capacity(num_envs);
        for (_, mut shard) in shards {
            slots.append(&mut shard);
        }
        Ok(VecEnv {
            slots,
            pool,
            cap,
            n_starts,
        })
    }

    pub fn num_envs(&self) -> usize {
        self.slots.len()
    }

    pub fn bullets_cap(&self) -> usize {
        self.cap
    }

    /// 当前每个 env 已 reset 选中的实际起点；纯读取，不修改随机数或 env 状态。
    pub fn current_start_indices(&self) -> Vec<usize> {
        self.slots
            .iter()
            .map(|slot| slot.env.current_start_index())
            .collect()
    }

    /// 逐字段核对缓冲长度（spec §3.1；形状 / dtype 由 Python 壳层的 numpy 视图保证）。
    fn check(&self, buf: &BufferSet<'_>) -> Result<(), String> {
        let want = buffer_sizes(self.slots.len(), self.cap);
        macro_rules! chk {
            ($name:ident) => {
                if buf.$name.len() != want.$name {
                    return Err(format!(
                        "buffer {}: len {} != {}",
                        stringify!($name),
                        buf.$name.len(),
                        want.$name
                    ));
                }
            };
        }
        chk!(frame);
        chk!(phase);
        chk!(player);
        chk!(enemies);
        chk!(enemies_count);
        chk!(bullets);
        chk!(bullets_offsets);
        chk!(items);
        chk!(items_offsets);
        chk!(lasers);
        chk!(lasers_count);
        chk!(bullets_total);
        chk!(bullets_dropped);
        chk!(events);
        chk!(done);
        chk!(ep_frames);
        chk!(warmup_retries);
        chk!(start_index);
        Ok(())
    }

    /// 全员新一局：并行 `reset` + 写观测，随后 CSR 压实；统计列清零。
    ///
    /// 构造时 `Env::new` 已 reset 过（构造即 reset）；此处会**再开一局**（每 env 的 counter +1、
    /// 多一次随机预热）。这是既定行为，确定性测试与 rl-bench 基线都依赖现状，不要「优化」掉。
    pub fn reset(&mut self, buf: &mut BufferSet<'_>) -> Result<(), String> {
        self.check(buf)?;
        let cap = self.cap;
        let threads = self.pool.current_num_threads();
        if threads == 1 {
            let shard = WorkShard {
                slots: &mut self.slots,
                actions: &[],
                player: buf.player,
                enemies: buf.enemies,
                enemies_count: buf.enemies_count,
                lasers: buf.lasers,
                lasers_count: buf.lasers_count,
                frame: buf.frame,
                phase: buf.phase,
                bullets_total: buf.bullets_total,
                bullets_dropped: buf.bullets_dropped,
                events: buf.events,
                done: buf.done,
                ep_frames: buf.ep_frames,
                warmup_retries: buf.warmup_retries,
                start_index: buf.start_index,
            };
            run_reset_shard(shard, cap);
            encode_csr_sticky::<false>(&self.pool, &mut self.slots, buf);
            return Ok(());
        }
        let shards = split_work_shards(&mut self.slots, &[], buf, threads * STEAL_SUBSHARDS);
        run_local_first(&self.pool, threads, shards, |shard| {
            run_reset_shard(shard, cap);
        });
        encode_csr_sticky::<false>(&self.pool, &mut self.slots, buf);
        Ok(())
    }

    /// Reassign selected slots to independent fixed-start evaluations. Unselected
    /// slots retain their state and observations in the caller's reused buffers.
    /// A start index of -1 parks the slot until its next assignment.
    pub fn reset_eval_slots(
        &mut self,
        slots: &[usize],
        start_indices: &[i32],
        replica_ids: &[u32],
        buf: &mut BufferSet<'_>,
    ) -> Result<(), String> {
        self.check(buf)?;
        if slots.len() != start_indices.len() || slots.len() != replica_ids.len() {
            return Err("slots, start_indices and replica_ids must have equal lengths".into());
        }
        let mut assignments = vec![None; self.slots.len()];
        for ((&slot, &start), &replica) in slots.iter().zip(start_indices).zip(replica_ids) {
            if slot >= self.slots.len() || start < -1 || start >= self.n_starts as i32 {
                return Err("invalid slot or start index".into());
            }
            if assignments[slot].replace((start, replica)).is_some() {
                return Err("duplicate slot".into());
            }
        }
        let cap = self.cap;
        let par_threads = self.pool.current_num_threads() > 1;
        let slots = &mut self.slots;
        self.pool.install(|| {
            par_work(slots, buf)
                .zip(assignments)
                .for_each(|(w, assignment)| {
                    let Some((start, replica)) = assignment else {
                        refresh_entities_if_dirty(w, cap);
                        return;
                    };
                    w.slot.active = start >= 0;
                    if !w.slot.active {
                        clear_parked(w);
                        return;
                    }
                    w.slot.env.reset_eval(start as usize, replica);
                    write_obs::<false>(
                        w.slot,
                        cap,
                        w.player,
                        w.enemies,
                        w.enemies_count,
                        w.lasers,
                        w.lasers_count,
                        w.frame,
                        w.phase,
                        w.bullets_total,
                        w.bullets_dropped,
                    );
                    w.events.fill(0);
                    *w.done = 0;
                    *w.ep_frames = 0;
                    *w.warmup_retries = 0;
                    *w.start_index = 0;
                });
            encode_csr_in_pool::<false>(slots, buf, par_threads);
        });
        Ok(())
    }

    /// 全员一步：并行 `step` + 写观测，随后 CSR 压实。
    ///
    /// `done != 0` 的 env 在其 `Slot` 内已自动 reset（`Env::step`），观测是新局第一帧。
    pub fn step(&mut self, actions: &[u32], buf: &mut BufferSet<'_>) -> Result<(), String> {
        self.step_inner::<false>(actions, None, buf).map(|_| ())
    }

    /// Step only selected slots, preserving the ready observation in reused buffers.
    /// Inactive slots emit no transition or terminal statistics.
    pub fn step_masked(
        &mut self,
        actions: &[u32],
        active: &[bool],
        buf: &mut BufferSet<'_>,
    ) -> Result<(), String> {
        self.step_inner::<false>(actions, Some(active), buf)
            .map(|_| ())
    }

    /// Step selected slots and write only the transition statistics, player,
    /// frame/phase, bullet totals, and nearest collidable bullet edge. Entity
    /// rows/counts and CSR offsets are stale until a full step or reset.
    /// Inactive slots return no transition and an infinite edge distance.
    pub fn step_masked_summary(
        &mut self,
        actions: &[u32],
        active: &[bool],
        near_edge: &mut [f32],
        fused_norm: bool,
        buf: &mut BufferSet<'_>,
    ) -> Result<(), String> {
        self.check(buf)?;
        let n = self.slots.len();
        if actions.len() != n || active.len() != n || near_edge.len() != n {
            return Err("actions, active and near_edge must have num_envs elements".into());
        }
        let cap = self.cap;
        let slots = &mut self.slots;
        self.pool.install(|| {
            par_work(slots, buf)
                .zip(actions)
                .zip(active)
                .zip(near_edge)
                .for_each(|(((w, &act), &active), near)| {
                    *near = f32::INFINITY;
                    if !w.slot.active {
                        clear_parked(w);
                        return;
                    }
                    if !active {
                        w.events.fill(0);
                        *w.done = 0;
                        *w.ep_frames = 0;
                        *w.warmup_retries = 0;
                        *w.start_index = w.slot.env.current_start_index() as i32;
                        return;
                    }
                    let out = w.slot.env.step(act);
                    w.events.copy_from_slice(&out.events);
                    *w.done = out.done;
                    *w.ep_frames = out.ep_frames;
                    *w.warmup_retries = out.warmup_retries;
                    *w.start_index = out.start_index;
                    let Slot {
                        env,
                        sel,
                        entities_dirty,
                        ..
                    } = w.slot;
                    let world = env.world();
                    encode::write_player(world, env.tables(), w.player);
                    *w.frame = world.frame();
                    *w.phase = encode::phase_bits(world);
                    let (stats, edge) = if fused_norm {
                        encode::bullet_summary::<true>(world, cap, sel)
                    } else {
                        encode::bullet_summary::<false>(world, cap, sel)
                    };
                    *w.bullets_total = stats.total as i32;
                    *w.bullets_dropped = stats.dropped as i32;
                    *near = edge;
                    *entities_dirty = true;
                });
        });
        Ok(())
    }

    /// Opt-in diagnostics. Normal `step` is specialized without clock reads.
    pub fn step_profiled(
        &mut self,
        actions: &[u32],
        buf: &mut BufferSet<'_>,
    ) -> Result<BatchProfile, String> {
        self.step_inner::<true>(actions, None, buf)
    }

    fn step_inner<const PROFILE: bool>(
        &mut self,
        actions: &[u32],
        active: Option<&[bool]>,
        buf: &mut BufferSet<'_>,
    ) -> Result<BatchProfile, String> {
        let total_start = start::<PROFILE>();
        let prepare_start = start::<PROFILE>();
        self.check(buf)?;
        if actions.len() != self.slots.len() {
            return Err(format!(
                "actions: len {} != num_envs {}",
                actions.len(),
                self.slots.len()
            ));
        }
        if active.is_some_and(|mask| mask.len() != self.slots.len()) {
            return Err("active: len != num_envs".into());
        }
        let cap = self.cap;
        let threads = self.pool.current_num_threads();
        let (parallel_step_observe, mut profile) = if active.is_none() {
            let prepare = elapsed(prepare_start);
            let parallel_start = start::<PROFILE>();
            if threads == 1 {
                let shard = WorkShard {
                    slots: &mut self.slots,
                    actions,
                    player: buf.player,
                    enemies: buf.enemies,
                    enemies_count: buf.enemies_count,
                    lasers: buf.lasers,
                    lasers_count: buf.lasers_count,
                    frame: buf.frame,
                    phase: buf.phase,
                    bullets_total: buf.bullets_total,
                    bullets_dropped: buf.bullets_dropped,
                    events: buf.events,
                    done: buf.done,
                    ep_frames: buf.ep_frames,
                    warmup_retries: buf.warmup_retries,
                    start_index: buf.start_index,
                };
                run_step_shard::<PROFILE>(shard, cap);
            } else {
                let shards =
                    split_work_shards(&mut self.slots, actions, buf, threads * STEAL_SUBSHARDS);
                run_local_first(&self.pool, threads, shards, |shard| {
                    run_step_shard::<PROFILE>(shard, cap);
                });
            }
            let parallel_step_observe = elapsed(parallel_start);
            let mut csr_profile = encode_csr_sticky::<PROFILE>(&self.pool, &mut self.slots, buf);
            csr_profile.prepare = prepare;
            (parallel_step_observe, csr_profile)
        } else {
            let par_threads = threads > 1;
            let slots = &mut self.slots;
            let prepare = elapsed(prepare_start);
            let (parallel_step_observe, mut csr_profile) = self.pool.install(|| {
                let parallel_start = start::<PROFILE>();
                par_work(slots, buf).enumerate().for_each(|(i, w)| {
                    if !w.slot.active {
                        clear_parked(w);
                        return;
                    }
                    if active.is_some_and(|mask| !mask[i]) {
                        w.events.fill(0);
                        *w.done = 0;
                        *w.ep_frames = 0;
                        *w.warmup_retries = 0;
                        *w.start_index = w.slot.env.current_start_index() as i32;
                        refresh_entities_if_dirty(w, cap);
                        return;
                    }
                    let act = actions[i];
                    let (out, env_profile) = if PROFILE {
                        w.slot.env.step_profiled(act)
                    } else {
                        (w.slot.env.step(act), Default::default())
                    };
                    w.events.copy_from_slice(&out.events);
                    *w.done = out.done;
                    *w.ep_frames = out.ep_frames;
                    *w.warmup_retries = out.warmup_retries;
                    *w.start_index = out.start_index;
                    let observation = write_obs::<PROFILE>(
                        w.slot,
                        cap,
                        w.player,
                        w.enemies,
                        w.enemies_count,
                        w.lasers,
                        w.lasers_count,
                        w.frame,
                        w.phase,
                        w.bullets_total,
                        w.bullets_dropped,
                    );
                    if PROFILE {
                        w.slot.profile = WorkProfile {
                            env: env_profile,
                            observation,
                        };
                    }
                });
                let parallel_step_observe = elapsed(parallel_start);
                let csr_profile = encode_csr_in_pool::<PROFILE>(slots, buf, par_threads);
                (parallel_step_observe, csr_profile)
            });
            csr_profile.prepare = prepare;
            (parallel_step_observe, csr_profile)
        };
        profile.parallel_step_observe = parallel_step_observe;
        let aggregate_start = start::<PROFILE>();
        if PROFILE {
            for slot in &self.slots {
                profile.workers += slot.profile;
            }
        }
        profile.aggregate = elapsed(aggregate_start);
        profile.total = elapsed(total_start);
        Ok(profile)
    }

    /// 课程学习：改起点采样权重（长度须等于起点数、全部有限 ≥ 0、总和 > 0；下一次 reset 生效）。
    ///
    /// **运行期口径**：允许单个起点 `weight == 0`（课程学习把某起点置零）；唯一硬约束是总和 > 0。
    /// 与构造期 `validate` 要求每个起点 `weight > 0` 不同。
    pub fn set_start_weights(&mut self, w: Vec<f64>) -> Result<(), String> {
        if w.len() != self.n_starts {
            return Err(format!(
                "weights: len {} != n_starts {}",
                w.len(),
                self.n_starts
            ));
        }
        if w.iter().any(|x| !x.is_finite() || *x < 0.0) {
            return Err("weights 必须为有限且非负".to_string());
        }
        if w.iter().sum::<f64>() <= 0.0 {
            return Err("weights 总和必须 > 0".to_string());
        }
        let w = Arc::new(w);
        for slot in &mut self.slots {
            slot.env.set_weights(w.clone());
        }
        Ok(())
    }

    /// 判定点写口（RL：判定点随机增大）：每个 env 追加的中弹判定半径，单位 px（长度须等于 env 数、全部有限、
    /// |x| ≤ 1024）。当前局立即生效，之后每次自动 reset 都按「角色表值 + extra」重设，直到再改；0 = 恢复表值。
    /// 浮点只在这里（断层线以上）换算成 `Fx`，引擎侧再钳 `[0, MAX_ENTITY_RADIUS]`。
    pub fn set_hit_radius_extra(&mut self, px: &[f64]) -> Result<(), String> {
        if px.len() != self.slots.len() {
            return Err(format!(
                "hit_radius_extra: len {} != num_envs {}",
                px.len(),
                self.slots.len()
            ));
        }
        if px.iter().any(|x| !x.is_finite() || x.abs() > 1024.0) {
            return Err("hit_radius_extra 必须有限且 |x| ≤ 1024".to_string());
        }
        for (slot, &x) in self.slots.iter_mut().zip(px) {
            slot.env
                .set_hit_extra(Fx::from_raw((x * 65536.0).round() as i32));
        }
        Ok(())
    }
}

/// 每个 worker 桶内的微片数：默认优先吃光自己的全部本地 NUMA 微片（零跨节点流量）；
/// 若某个核心被 OS 抢占或撞上长尾 reset，空闲邻近核才偷走其剩余微片消除尾延迟。
const STEAL_SUBSHARDS: usize = 4;

/// 线程/分片 `idx` 的连续区间 `[lo, hi)`（`threads` 桶与 `threads * STEAL_SUBSHARDS` 微片边界严格嵌套对齐）。
#[inline]
fn shard_range(n: usize, idx: usize, total: usize) -> (usize, usize) {
    (idx * n / total, (idx + 1) * n / total)
}

/// NUMA 本地优先 + 邻近偷工调度：每线程先消费自己桶内的 `STEAL_SUBSHARDS` 个本地连续微片，
/// 空闲后再按 `(tid + 1) % threads` 顺序帮助被抢占的邻近线程。原子游标保证每片至多被一个线程取走。
fn run_local_first<T: Send>(
    pool: &rayon::ThreadPool,
    threads: usize,
    shards: Vec<Mutex<Option<T>>>,
    run: impl Fn(T) + Sync,
) {
    let cursors: Vec<AtomicUsize> = (0..threads).map(|_| AtomicUsize::new(0)).collect();
    pool.broadcast(|ctx| {
        let tid = ctx.index();
        let drain_bucket = |bucket: usize| {
            let base = bucket * STEAL_SUBSHARDS;
            loop {
                let k = cursors[bucket].fetch_add(1, Ordering::Relaxed);
                if k >= STEAL_SUBSHARDS {
                    break;
                }
                if let Some(item) = shards[base + k].lock().unwrap().take() {
                    run(item);
                }
            }
        };
        drain_bucket(tid);
        for offset in 1..threads {
            let victim = (tid + offset) % threads;
            if cursors[victim].load(Ordering::Relaxed) < STEAL_SUBSHARDS {
                drain_bucket(victim);
            }
        }
    });
}

struct WorkShard<'a> {
    slots: &'a mut [Slot],
    actions: &'a [u32],
    player: &'a mut [u8],
    enemies: &'a mut [u8],
    enemies_count: &'a mut [i32],
    lasers: &'a mut [u8],
    lasers_count: &'a mut [i32],
    frame: &'a mut [u32],
    phase: &'a mut [u32],
    bullets_total: &'a mut [i32],
    bullets_dropped: &'a mut [i32],
    events: &'a mut [i32],
    done: &'a mut [u8],
    ep_frames: &'a mut [i32],
    warmup_retries: &'a mut [i32],
    start_index: &'a mut [i32],
}

fn split_work_shards<'a>(
    mut slots: &'a mut [Slot],
    mut actions: &'a [u32],
    buf: &'a mut BufferSet<'_>,
    threads: usize,
) -> Vec<Mutex<Option<WorkShard<'a>>>> {
    let n = slots.len();
    let e_stride = ENEMIES_CAP * ENEMIES.stride;
    let l_stride = LASERS_CAP * LASERS.stride;
    let mut player = &mut *buf.player;
    let mut enemies = &mut *buf.enemies;
    let mut enemies_count = &mut *buf.enemies_count;
    let mut lasers = &mut *buf.lasers;
    let mut lasers_count = &mut *buf.lasers_count;
    let mut frame = &mut *buf.frame;
    let mut phase = &mut *buf.phase;
    let mut bullets_total = &mut *buf.bullets_total;
    let mut bullets_dropped = &mut *buf.bullets_dropped;
    let mut events = &mut *buf.events;
    let mut done = &mut *buf.done;
    let mut ep_frames = &mut *buf.ep_frames;
    let mut warmup_retries = &mut *buf.warmup_retries;
    let mut start_index = &mut *buf.start_index;

    let mut out = Vec::with_capacity(threads);
    for tid in 0..threads {
        let (lo, hi) = shard_range(n, tid, threads);
        let len = hi - lo;
        let (s_h, s_t) = slots.split_at_mut(len);
        slots = s_t;
        let (a_h, a_t) = if actions.is_empty() {
            (&[][..], &[][..])
        } else {
            actions.split_at(len)
        };
        actions = a_t;
        let (p_h, p_t) = player.split_at_mut(len * 36);
        player = p_t;
        let (e_h, e_t) = enemies.split_at_mut(len * e_stride);
        enemies = e_t;
        let (ec_h, ec_t) = enemies_count.split_at_mut(len);
        enemies_count = ec_t;
        let (l_h, l_t) = lasers.split_at_mut(len * l_stride);
        lasers = l_t;
        let (lc_h, lc_t) = lasers_count.split_at_mut(len);
        lasers_count = lc_t;
        let (fr_h, fr_t) = frame.split_at_mut(len);
        frame = fr_t;
        let (ph_h, ph_t) = phase.split_at_mut(len);
        phase = ph_t;
        let (bt_h, bt_t) = bullets_total.split_at_mut(len);
        bullets_total = bt_t;
        let (bd_h, bd_t) = bullets_dropped.split_at_mut(len);
        bullets_dropped = bd_t;
        let (ev_h, ev_t) = events.split_at_mut(len * EVENTS);
        events = ev_t;
        let (dn_h, dn_t) = done.split_at_mut(len);
        done = dn_t;
        let (ef_h, ef_t) = ep_frames.split_at_mut(len);
        ep_frames = ef_t;
        let (wr_h, wr_t) = warmup_retries.split_at_mut(len);
        warmup_retries = wr_t;
        let (si_h, si_t) = start_index.split_at_mut(len);
        start_index = si_t;
        out.push(Mutex::new(Some(WorkShard {
            slots: s_h,
            actions: a_h,
            player: p_h,
            enemies: e_h,
            enemies_count: ec_h,
            lasers: l_h,
            lasers_count: lc_h,
            frame: fr_h,
            phase: ph_h,
            bullets_total: bt_h,
            bullets_dropped: bd_h,
            events: ev_h,
            done: dn_h,
            ep_frames: ef_h,
            warmup_retries: wr_h,
            start_index: si_h,
        })));
    }
    out
}

fn run_reset_shard(shard: WorkShard<'_>, cap: usize) {
    let e_stride = ENEMIES_CAP * ENEMIES.stride;
    let l_stride = LASERS_CAP * LASERS.stride;
    for i in 0..shard.slots.len() {
        let slot = &mut shard.slots[i];
        let player = &mut shard.player[i * 36..(i + 1) * 36];
        let enemies = &mut shard.enemies[i * e_stride..(i + 1) * e_stride];
        let lasers = &mut shard.lasers[i * l_stride..(i + 1) * l_stride];
        let events = &mut shard.events[i * EVENTS..(i + 1) * EVENTS];
        if !slot.active {
            clear_parked(Work {
                slot,
                player,
                enemies,
                enemies_count: &mut shard.enemies_count[i],
                lasers,
                lasers_count: &mut shard.lasers_count[i],
                frame: &mut shard.frame[i],
                phase: &mut shard.phase[i],
                bullets_total: &mut shard.bullets_total[i],
                bullets_dropped: &mut shard.bullets_dropped[i],
                events,
                done: &mut shard.done[i],
                ep_frames: &mut shard.ep_frames[i],
                warmup_retries: &mut shard.warmup_retries[i],
                start_index: &mut shard.start_index[i],
            });
            continue;
        }
        slot.env.reset();
        write_obs::<false>(
            slot,
            cap,
            player,
            enemies,
            &mut shard.enemies_count[i],
            lasers,
            &mut shard.lasers_count[i],
            &mut shard.frame[i],
            &mut shard.phase[i],
            &mut shard.bullets_total[i],
            &mut shard.bullets_dropped[i],
        );
        events.fill(0);
        shard.done[i] = 0;
        shard.ep_frames[i] = 0;
        shard.warmup_retries[i] = 0;
        shard.start_index[i] = 0;
    }
}

fn run_step_shard<const PROFILE: bool>(shard: WorkShard<'_>, cap: usize) {
    let e_stride = ENEMIES_CAP * ENEMIES.stride;
    let l_stride = LASERS_CAP * LASERS.stride;
    for i in 0..shard.slots.len() {
        let slot = &mut shard.slots[i];
        let player = &mut shard.player[i * 36..(i + 1) * 36];
        let enemies = &mut shard.enemies[i * e_stride..(i + 1) * e_stride];
        let lasers = &mut shard.lasers[i * l_stride..(i + 1) * l_stride];
        let events = &mut shard.events[i * EVENTS..(i + 1) * EVENTS];
        if !slot.active {
            clear_parked(Work {
                slot,
                player,
                enemies,
                enemies_count: &mut shard.enemies_count[i],
                lasers,
                lasers_count: &mut shard.lasers_count[i],
                frame: &mut shard.frame[i],
                phase: &mut shard.phase[i],
                bullets_total: &mut shard.bullets_total[i],
                bullets_dropped: &mut shard.bullets_dropped[i],
                events,
                done: &mut shard.done[i],
                ep_frames: &mut shard.ep_frames[i],
                warmup_retries: &mut shard.warmup_retries[i],
                start_index: &mut shard.start_index[i],
            });
            continue;
        }
        let act = shard.actions[i];
        let (out, env_profile) = if PROFILE {
            slot.env.step_profiled(act)
        } else {
            (slot.env.step(act), Default::default())
        };
        events.copy_from_slice(&out.events);
        shard.done[i] = out.done;
        shard.ep_frames[i] = out.ep_frames;
        shard.warmup_retries[i] = out.warmup_retries;
        shard.start_index[i] = out.start_index;
        let observation = write_obs::<PROFILE>(
            slot,
            cap,
            player,
            enemies,
            &mut shard.enemies_count[i],
            lasers,
            &mut shard.lasers_count[i],
            &mut shard.frame[i],
            &mut shard.phase[i],
            &mut shard.bullets_total[i],
            &mut shard.bullets_dropped[i],
        );
        if PROFILE {
            slot.profile = WorkProfile {
                env: env_profile,
                observation,
            };
        }
    }
}

struct CsrShard<'a> {
    slots: &'a mut [Slot],
    bullets: &'a mut [u8],
    items: &'a mut [u8],
}

/// Worker-sticky CSR 直写：与 `VecEnv::new` / `run_step_shard` 共用完全相同的线程分片 `[lo, hi)`，
/// 保持 100% NUMA 本地与 L2/L3 热缓存，且仅按线程数 `T` 切分一次（零 per-env `Vec` 分配）。
fn encode_csr_sticky<const PROFILE: bool>(
    pool: &rayon::ThreadPool,
    slots: &mut [Slot],
    buf: &mut BufferSet<'_>,
) -> BatchProfile {
    const PAR_ENCODE_ROWS: usize = 512;

    let mut profile = BatchProfile::default();
    let prefix_start = start::<PROFILE>();
    let n = slots.len();
    let mut total_bullets = 0usize;
    buf.bullets_offsets[0] = 0;
    for (i, s) in slots.iter().enumerate() {
        total_bullets += s.nb;
        buf.bullets_offsets[i + 1] = total_bullets as i32;
    }
    let mut total_items = 0usize;
    buf.items_offsets[0] = 0;
    for (i, s) in slots.iter().enumerate() {
        total_items += s.ni;
        buf.items_offsets[i + 1] = total_items as i32;
    }
    profile.prefix = elapsed(prefix_start);

    let bullet_bytes = total_bullets * 30;
    let item_bytes = total_items * 18;
    if bullet_bytes == 0 && item_bytes == 0 {
        return profile;
    }

    let threads = pool.current_num_threads();
    let use_par =
        threads > 1 && (total_bullets >= PAR_ENCODE_ROWS || total_items >= PAR_ENCODE_ROWS);
    let split_start = start::<PROFILE>();
    if !use_par {
        profile.split = elapsed(split_start);
        let scatter_start = start::<PROFILE>();
        encode_csr_slice(
            slots,
            &mut buf.bullets[..bullet_bytes],
            &mut buf.items[..item_bytes],
        );
        profile.scatter = elapsed(scatter_start);
        return profile;
    }

    let total_shards = threads * STEAL_SUBSHARDS;
    let mut rem_slots = &mut *slots;
    let mut rem_bullets = &mut buf.bullets[..bullet_bytes];
    let mut rem_items = &mut buf.items[..item_bytes];
    let mut shards = Vec::with_capacity(total_shards);
    for idx in 0..total_shards {
        let (lo, hi) = shard_range(n, idx, total_shards);
        let (s_h, s_t) = rem_slots.split_at_mut(hi - lo);
        rem_slots = s_t;
        let b_len = (buf.bullets_offsets[hi] - buf.bullets_offsets[lo]) as usize * 30;
        let (b_h, b_t) = rem_bullets.split_at_mut(b_len);
        rem_bullets = b_t;
        let i_len = (buf.items_offsets[hi] - buf.items_offsets[lo]) as usize * 18;
        let (i_h, i_t) = rem_items.split_at_mut(i_len);
        rem_items = i_t;
        shards.push(Mutex::new(Some(CsrShard {
            slots: s_h,
            bullets: b_h,
            items: i_h,
        })));
    }
    profile.split = elapsed(split_start);

    let scatter_start = start::<PROFILE>();
    run_local_first(pool, threads, shards, |shard| {
        encode_csr_slice(shard.slots, shard.bullets, shard.items);
    });
    profile.scatter = elapsed(scatter_start);
    profile
}

fn encode_csr_slice(slots: &mut [Slot], bullets_dst: &mut [u8], items_dst: &mut [u8]) {
    if !bullets_dst.is_empty() {
        let mut off = 0usize;
        for s in slots.iter_mut() {
            let len = s.nb * 30;
            if len > 0 {
                let written = encode::write_selected_bullets(
                    s.env.world(),
                    &mut s.sel,
                    &mut bullets_dst[off..off + len],
                );
                debug_assert_eq!(written, s.nb);
                off += len;
            }
        }
    }
    if !items_dst.is_empty() {
        let mut off = 0usize;
        for s in slots.iter() {
            let len = s.ni * 18;
            if len > 0 {
                let written = encode::write_items(s.env.world(), &mut items_dst[off..off + len]);
                debug_assert_eq!(written, s.ni);
                off += len;
            }
        }
    }
}

/// 两阶段直写 CSR（在已进入的 `pool.install` 上下文内执行，避免二次线程池切换）：
///
/// 1. 串行按 env 索引序算 bullets/items 前缀和（写入 `*_offsets`）；
/// 2. 直接编码进最终不相交 CSR 切片（零中间 `Slot` 暂存区、零 60 MiB/步二次拷贝）。
///
/// 结果字节只由 env 索引序与各 `Slot` 世界状态决定，与线程数/调度无关。
fn encode_csr_in_pool<const PROFILE: bool>(
    slots: &mut [Slot],
    buf: &mut BufferSet<'_>,
    par_threads: bool,
) -> BatchProfile {
    /// Below this row count, serial direct encode avoids Rayon barrier overhead.
    const PAR_ENCODE_BULLETS: usize = 512;
    const PAR_ENCODE_ITEMS: usize = 512;

    let mut profile = BatchProfile::default();
    let prefix_start = start::<PROFILE>();
    let n = slots.len();
    let mut total_bullets = 0usize;
    buf.bullets_offsets[0] = 0;
    for (i, s) in slots.iter().enumerate() {
        total_bullets += s.nb;
        buf.bullets_offsets[i + 1] = total_bullets as i32;
    }
    let mut total_items = 0usize;
    buf.items_offsets[0] = 0;
    for (i, s) in slots.iter().enumerate() {
        total_items += s.ni;
        buf.items_offsets[i + 1] = total_items as i32;
    }
    profile.prefix = elapsed(prefix_start);

    let bullet_bytes = total_bullets * 30;
    let item_bytes = total_items * 18;
    let par_bullets = par_threads && total_bullets >= PAR_ENCODE_BULLETS;
    let par_items = par_threads && total_items >= PAR_ENCODE_ITEMS;

    let split_start = start::<PROFILE>();
    let bullet_dst = if par_bullets {
        let mut rest = &mut buf.bullets[..bullet_bytes];
        let mut dst: Vec<&mut [u8]> = Vec::with_capacity(n);
        for s in slots.iter() {
            let (head, tail) = rest.split_at_mut(s.nb * 30);
            dst.push(head);
            rest = tail;
        }
        Some(dst)
    } else {
        None
    };
    let item_dst = if par_items {
        let mut rest = &mut buf.items[..item_bytes];
        let mut dst: Vec<&mut [u8]> = Vec::with_capacity(n);
        for s in slots.iter() {
            let (head, tail) = rest.split_at_mut(s.ni * 18);
            dst.push(head);
            rest = tail;
        }
        Some(dst)
    } else {
        None
    };
    profile.split = elapsed(split_start);

    let scatter_start = start::<PROFILE>();
    if let Some(dsts) = bullet_dst {
        dsts.into_par_iter()
            .zip(slots.par_iter_mut())
            .for_each(|(dst, s)| {
                if s.nb > 0 {
                    let written = encode::write_selected_bullets(s.env.world(), &mut s.sel, dst);
                    debug_assert_eq!(written, s.nb);
                }
            });
    } else if bullet_bytes > 0 {
        let mut off = 0usize;
        for s in slots.iter_mut() {
            let len = s.nb * 30;
            if len > 0 {
                let written = encode::write_selected_bullets(
                    s.env.world(),
                    &mut s.sel,
                    &mut buf.bullets[off..off + len],
                );
                debug_assert_eq!(written, s.nb);
                off += len;
            }
        }
    }

    if let Some(dsts) = item_dst {
        dsts.into_par_iter()
            .zip(slots.par_iter())
            .for_each(|(dst, s)| {
                if s.ni > 0 {
                    let written = encode::write_items(s.env.world(), dst);
                    debug_assert_eq!(written, s.ni);
                }
            });
    } else if item_bytes > 0 {
        let mut off = 0usize;
        for s in slots.iter() {
            let len = s.ni * 18;
            if len > 0 {
                let written = encode::write_items(s.env.world(), &mut buf.items[off..off + len]);
                debug_assert_eq!(written, s.ni);
                off += len;
            }
        }
    }
    profile.scatter = elapsed(scatter_start);
    profile
}

/// 零堆分配构造按-env 不相交并行迭代器：把 `buf` 各字段切片与 `slots` 直接配对。
fn par_work<'a>(
    slots: &'a mut [Slot],
    buf: &'a mut BufferSet<'_>,
) -> impl IndexedParallelIterator<Item = Work<'a>> {
    let a = (
        slots.par_iter_mut(),
        buf.player.par_chunks_mut(36),
        buf.enemies.par_chunks_mut(ENEMIES_CAP * ENEMIES.stride),
        buf.enemies_count.par_iter_mut(),
        buf.lasers.par_chunks_mut(LASERS_CAP * LASERS.stride),
        buf.lasers_count.par_iter_mut(),
        buf.frame.par_iter_mut(),
        buf.phase.par_iter_mut(),
    );
    let b = (
        buf.bullets_total.par_iter_mut(),
        buf.bullets_dropped.par_iter_mut(),
        buf.events.par_chunks_mut(EVENTS),
        buf.done.par_iter_mut(),
        buf.ep_frames.par_iter_mut(),
        buf.warmup_retries.par_iter_mut(),
        buf.start_index.par_iter_mut(),
    );
    (a, b).into_par_iter().map(
        |(
            (slot, player, enemies, enemies_count, lasers, lasers_count, frame, phase),
            (bullets_total, bullets_dropped, events, done, ep_frames, warmup_retries, start_index),
        )| Work {
            slot,
            player,
            enemies,
            enemies_count,
            lasers,
            lasers_count,
            frame,
            phase,
            bullets_total,
            bullets_dropped,
            events,
            done,
            ep_frames,
            warmup_retries,
            start_index,
        },
    )
}

/// Parked slots have no valid entities or episode statistics.
fn clear_parked(w: Work<'_>) {
    w.slot.entities_dirty = false;
    w.slot.nb = 0;
    w.slot.ni = 0;
    w.slot.profile = WorkProfile::default();
    w.player.fill(0);
    *w.enemies_count = 0;
    *w.lasers_count = 0;
    *w.frame = 0;
    *w.phase = 0;
    *w.bullets_total = 0;
    *w.bullets_dropped = 0;
    w.events.fill(0);
    *w.done = 0;
    *w.ep_frames = 0;
    *w.warmup_retries = 0;
    *w.start_index = -1;
}

/// 写一个 env 的定长观测 + 选弹/道具计数（CSR 行在阶段 2 直写调用方缓冲）。
///
/// 并行闭包内调用，`slot` 与各缓冲段均为该 env 独占。
#[allow(clippy::too_many_arguments)] // 按 BufferSet 字段逐参传入，拆包更难读
fn write_obs<const PROFILE: bool>(
    slot: &mut Slot,
    cap: usize,
    player_row: &mut [u8],
    enemies_rows: &mut [u8],
    enemies_count: &mut i32,
    lasers_rows: &mut [u8],
    lasers_count: &mut i32,
    frame: &mut u32,
    phase: &mut u32,
    bullets_total: &mut i32,
    bullets_dropped: &mut i32,
) -> ObservationProfile {
    let small_start = start::<PROFILE>();
    let w = slot.env.world();
    encode::write_player(w, slot.env.tables(), player_row);
    *phase = encode::phase_bits(w);
    *frame = w.frame();
    let player_time = elapsed(small_start);
    let mut profile = write_entities::<PROFILE>(
        slot,
        cap,
        enemies_rows,
        enemies_count,
        lasers_rows,
        lasers_count,
        bullets_total,
        bullets_dropped,
    );
    // write_entities times its own enemy rows, add the player/phase/frame overhead.
    profile.small += player_time;
    profile
}

/// The player/frame were already written by the summary tick. Materialize the
/// omitted entities without stepping or changing that ready player snapshot.
fn refresh_entities_if_dirty(w: Work<'_>, cap: usize) {
    if w.slot.entities_dirty {
        write_entities::<false>(
            w.slot,
            cap,
            w.enemies,
            w.enemies_count,
            w.lasers,
            w.lasers_count,
            w.bullets_total,
            w.bullets_dropped,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn write_entities<const PROFILE: bool>(
    slot: &mut Slot,
    cap: usize,
    enemies_rows: &mut [u8],
    enemies_count: &mut i32,
    lasers_rows: &mut [u8],
    lasers_count: &mut i32,
    bullets_total: &mut i32,
    bullets_dropped: &mut i32,
) -> ObservationProfile {
    let mut profile = ObservationProfile::default();
    let small_start = start::<PROFILE>();
    let Slot {
        env,
        sel,
        nb,
        ni,
        entities_dirty,
        ..
    } = slot;
    let w = env.world();
    *enemies_count = encode::write_enemies(w, enemies_rows) as i32;
    profile.small = elapsed(small_start);
    *entities_dirty = false;
    let laser_start = start::<PROFILE>();
    *lasers_count = encode::write_lasers(w, lasers_rows) as i32;
    profile.lasers = elapsed(laser_start);
    let (stats, bullet_profile) = encode::select_bullets_for_csr::<PROFILE>(w, cap, sel);
    profile.bullets = bullet_profile;
    let BulletStats {
        count,
        total,
        dropped,
    } = stats;
    *nb = count;
    *bullets_total = total as i32;
    *bullets_dropped = dropped as i32;
    let item_start = start::<PROFILE>();
    *ni = encode::count_items(w);
    profile.items = elapsed(item_start);
    profile
}
