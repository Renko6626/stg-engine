//! 性能剖析工具：`profile core`（单线程逐相位拆解）与 `profile parallel`（大规模并行扩展与归因）。
//!
//! 断层线以上，允许浮点与 `std::time::Instant`；不改变模拟确定性，不污染 `stg-core`。

use std::process::ExitCode;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use stg_core::bullets::BulletInit;
use stg_core::ecl::binding::EclOwner;
use stg_core::ecl::image::EclImage;
use stg_core::enemy::{EnemyHandle, EnemyInit};
use stg_core::field::{FIELD_CLEAR_BULLETS, FIELD_RADIUS_FULLSCREEN, FieldInit};
use stg_core::input::{BTN_LEFT, BTN_RIGHT, BTN_SHOT, BTN_SLOW, BTN_UP, InputFrame};
use stg_core::math::{Angle, Fx};
use stg_core::player::Loadout;
use stg_core::step::{STEP_PHASE_NAMES, World, step_with_director, step_with_phase_hook};
use stg_core::tables::TABLES_V0;
use stg_core::world::WorldBody;
use stg_core::xform::{OP_SET_ANG_VEL, XformSlot};
use stg_rl::env::{EndOn, EnvConfig, Start, compile};
use stg_rl::layout::BULLETS_CAP_DEFAULT;
use stg_rl::profile::BatchProfile;
use stg_rl::vec_env::{OwnedBuffers, VecEnv};

const BENCH_SRC: &str = include_str!("../scenes/bench.ecl");
const DENSE_TEMPLATE: &str = include_str!("../scenes/rl_dense.ecl");

pub(crate) fn cmd_profile(args: &[String]) -> ExitCode {
    let res = match args.first().map(String::as_str) {
        Some("core") => cmd_profile_core(&args[1..]),
        Some("parallel") => cmd_profile_parallel(&args[1..]),
        _ => Err(
            "usage: stg-harness profile <core [--frames N] [--warmup W] [--ecl PATH] [--mark M] [--rank R] | parallel [--envs N] [--steps S] [--threads 1,2,4,8] [--warmup W] [--workload default|dense] [--density K] [--cap C] [--mode all|core|vecenv]>"
                .to_string(),
        ),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("profile: {e}");
            ExitCode::FAILURE
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// profile core —— 单线程热态 step + 逐相位拆解 + copy_into / checksum 带宽
// ═══════════════════════════════════════════════════════════════════════════

struct CoreOpts {
    frames: u32,
    warmup: u32,
    ecl: Option<String>,
    mark: i32,
    rank: i32,
}

impl Default for CoreOpts {
    fn default() -> Self {
        Self {
            frames: 2000,
            warmup: 160,
            ecl: None,
            mark: 0,
            rank: 2,
        }
    }
}

fn parse_core_opts(args: &[String]) -> Result<CoreOpts, String> {
    let mut o = CoreOpts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--frames" => o.frames = parse_u32(args, i, "--frames")?,
            "--warmup" => o.warmup = parse_u32(args, i, "--warmup")?,
            "--mark" => o.mark = parse_i32(args, i, "--mark")?,
            "--rank" => o.rank = parse_i32(args, i, "--rank")?,
            "--ecl" => {
                o.ecl = Some(
                    args.get(i + 1)
                        .ok_or_else(|| "--ecl 缺少路径".to_string())?
                        .clone(),
                );
            }
            other => return Err(format!("未知参数 {other}")),
        }
        i += 2;
    }
    if o.frames == 0 {
        return Err("--frames 必须 > 0".into());
    }
    Ok(o)
}

struct CoreSample {
    hot_mean_us: f64,
    hot_p50_us: f64,
    hot_p99_us: f64,
    phase_us: [f64; STEP_PHASE_NAMES.len()],
    avg_bullets: f64,
    avg_enemies: f64,
    avg_tasks: f64,
    faults: u32,
}

fn measure_core_scene<Build, Dir, Inp>(
    warmup: u32,
    frames: u32,
    mut build: Build,
    mut make_dir: impl FnMut() -> Dir,
    mut input_of: Inp,
) -> CoreSample
where
    Build: FnMut() -> (Box<World>, EclImage),
    Dir: FnMut(&mut WorldBody, u32),
    Inp: FnMut(u32) -> InputFrame,
{
    // Pass A: 无相位探针、无快照/校验和驱逐缓存的热态连续 step。
    let (mut w, ecl) = build();
    let mut dir = make_dir();
    for f in 0..warmup {
        let inp = input_of(f);
        step_with_director(&mut w, &TABLES_V0, &ecl, &inp, |b| dir(b, f));
    }
    let mut per_frame_ns = Vec::with_capacity(frames as usize);
    let wall_t0 = Instant::now();
    for f in warmup..(warmup + frames) {
        let inp = input_of(f);
        let t0 = Instant::now();
        step_with_director(&mut w, &TABLES_V0, &ecl, &inp, |b| dir(b, f));
        per_frame_ns.push(t0.elapsed().as_nanos() as u64);
    }
    let wall_ns = wall_t0.elapsed().as_nanos() as f64;
    per_frame_ns.sort_unstable();
    let hot_mean_us = wall_ns / (frames as f64 * 1000.0);
    let hot_p50_us = per_frame_ns[per_frame_ns.len() / 2] as f64 / 1000.0;
    let hot_p99_us =
        per_frame_ns[(per_frame_ns.len() * 99 / 100).min(per_frame_ns.len() - 1)] as f64 / 1000.0;

    // Pass B: 从同一起点重跑，挂零侵入相位探针采集逐相位耗时与实体统计。
    let (mut w2, ecl2) = build();
    let mut dir2 = make_dir();
    for f in 0..warmup {
        let inp = input_of(f);
        step_with_director(&mut w2, &TABLES_V0, &ecl2, &inp, |b| dir2(b, f));
    }
    let mut phase_samples: [Vec<u64>; STEP_PHASE_NAMES.len()] =
        std::array::from_fn(|_| Vec::with_capacity(frames as usize));
    let mut bullets_sum = 0u64;
    let mut enemies_sum = 0u64;
    let mut tasks_sum = 0u64;
    for f in warmup..(warmup + frames) {
        let inp = input_of(f);
        let mut prev = Instant::now();
        step_with_phase_hook(
            &mut w2,
            &TABLES_V0,
            &ecl2,
            &inp,
            |b| dir2(b, f),
            |idx| {
                let now = Instant::now();
                phase_samples[idx].push(now.duration_since(prev).as_nanos() as u64);
                prev = now;
            },
        );
        let v = w2.view();
        bullets_sum += v.bullets().iter_alive().count() as u64;
        enemies_sum += v.enemies().iter_alive().count() as u64;
        tasks_sum += w2.tasks().iter_alive().count() as u64;
    }
    let mut phase_us = [0.0f64; STEP_PHASE_NAMES.len()];
    for (dst, samples) in phase_us.iter_mut().zip(phase_samples.iter_mut()) {
        samples.sort_unstable();
        // 截去顶部 2% 屏蔽共享宿主机偶发 OS 抢占尖刺，同时保留周期性发弹/清场开销。
        let keep = (samples.len() * 98 / 100).max(1);
        let sum: u64 = samples[..keep].iter().sum();
        *dst = sum as f64 / (keep as f64 * 1000.0);
    }
    CoreSample {
        hot_mean_us,
        hot_p50_us,
        hot_p99_us,
        phase_us,
        avg_bullets: bullets_sum as f64 / frames as f64,
        avg_enemies: enemies_sum as f64 / frames as f64,
        avg_tasks: tasks_sum as f64 / frames as f64,
        faults: w2.view().diag().task_faults,
    }
}

fn print_core_header() {
    println!(
        "{:<16} {:>6} {:>5} {:>4} | {:>7} {:>7} {:>7} | {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6} {:>6}",
        "scene",
        "bult",
        "enm",
        "tsk",
        "meanµs",
        "p50µs",
        "p99µs",
        "beg+in",
        "ecl",
        "dir",
        "ply",
        "xform",
        "integ",
        "coll",
        "settl",
        "clean"
    );
    println!("{}", "-".repeat(126));
}

fn print_core_row(name: &str, s: &CoreSample) {
    println!(
        "{:<16} {:>6.0} {:>5.1} {:>4.0} | {:>7.2} {:>7.2} {:>7.2} | {:>6.2} {:>6.2} {:>6.2} {:>6.2} {:>6.2} {:>6.2} {:>6.2} {:>6.2} {:>6.2}{}",
        name,
        s.avg_bullets,
        s.avg_enemies,
        s.avg_tasks,
        s.hot_mean_us,
        s.hot_p50_us,
        s.hot_p99_us,
        s.phase_us[0],
        s.phase_us[1],
        s.phase_us[2],
        s.phase_us[3],
        s.phase_us[4],
        s.phase_us[5],
        s.phase_us[6],
        s.phase_us[7],
        s.phase_us[8],
        if s.faults > 0 {
            format!("  [faults={}]", s.faults)
        } else {
            String::new()
        }
    );
}

fn cmd_profile_core(args: &[String]) -> Result<(), String> {
    let o = parse_core_opts(args)?;
    if cfg!(debug_assertions) {
        println!("⚠ debug 构建——请使用 cargo run --release -p stg-harness -- profile core");
    }
    let world_sz = std::mem::size_of::<World>();
    println!(
        "# profile core (hot continuous step; warmup={} frames={}; World={} B = {:.2} MiB)",
        o.warmup,
        o.frames,
        world_sz,
        world_sz as f64 / (1024.0 * 1024.0)
    );
    print_core_header();

    if let Some(path) = &o.ecl {
        let units = crate::collect_units(path).map_err(|e| format!("读取 {path} 失败: {e}"))?;
        let image = stg_ecl_compiler::lang::compile_units(&units)
            .map_err(|errs| format!("编译 {path} 失败: {} 条错误", errs.len()))?;
        let sample = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let w = World::new_game_at(1, o.rank, o.mark, Loadout::default(), &image)
                    .unwrap_or_else(|e| panic!("new_game_at 失败: {e:?}"));
                (w, image.clone())
            },
            || |_: &mut WorldBody, _: u32| {},
            |f| {
                let mut inp = InputFrame::empty(f);
                inp.actions[0].buttons = BTN_SHOT;
                inp
            },
        );
        print_core_row(path.rsplit('/').next().unwrap_or(path), &sample);
        return Ok(());
    }

    // 预热 CPU 频率（~150ms 触发睿频稳态）与缓存。
    let _ = measure_core_scene(
        120,
        8000,
        || {
            let mut w = World::new(0xBE9C);
            w.body.set_player_power(0, 400);
            (w, EclImage::empty())
        },
        || ladder_director(512, false),
        ladder_input,
    );

    // 1. 弹池阶梯
    for &(name, target, xf) in &[
        ("dumb_1024", 1024usize, false),
        ("dumb_4096", 4096, false),
        ("dumb_8192", 8192, false),
        ("xform_2048", 2048, true),
    ] {
        let s = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let mut w = World::new(0xBE9C);
                w.body.set_player_power(0, 400);
                (w, EclImage::empty())
            },
            || ladder_director(target, xf),
            ladder_input,
        );
        print_core_row(name, &s);
    }

    // 2. 全混合
    {
        let s = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let mut w = World::new(0xBE9C);
                w.body.set_player_power(0, 400);
                (w, EclImage::empty())
            },
            mix_director,
            |f| {
                let mut inp = InputFrame::empty(f);
                inp.actions[0].buttons = BTN_SHOT | BTN_SLOW | if f % 90 < 50 { BTN_UP } else { 0 };
                inp
            },
        );
        print_core_row("mix", &s);
    }

    // 3. ECL 饱和三档
    let bench_img =
        stg_ecl_compiler::lang::compile(BENCH_SRC, "bench.ecl").expect("bench.ecl 编译失败");
    for &(name, entry) in &[
        ("ecl_tasks_256", "bench_tasks"),
        ("syscall_dense", "bench_syscalls"),
        ("shooter_ring", "bench_shooter"),
    ] {
        let s = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let mut w = World::new(0xBE9C);
                w.spawn_entry_named(&bench_img, entry, &[], EclOwner::Stage)
                    .expect("spawn bench entry");
                (w, bench_img.clone())
            },
            || |_: &mut WorldBody, _: u32| {},
            InputFrame::empty,
        );
        print_core_row(name, &s);
    }

    // 4. 敌插值 256（笛卡尔 vs 极坐标）
    for &(name, cart) in &[("enemy_cart_256", true), ("enemy_polar_256", false)] {
        let handles_cell = std::cell::RefCell::new(Vec::<EnemyHandle>::new());
        let s = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let mut w = World::new(0xBE9C);
                let hs = fill_enemy_grid(&mut w);
                *handles_cell.borrow_mut() = hs;
                (w, EclImage::empty())
            },
            || {
                let hs = handles_cell.borrow().clone();
                move |b: &mut WorldBody, f: u32| rearm_enemy_vel(b, &hs, cart, f)
            },
            InputFrame::empty,
        );
        print_core_row(name, &s);
    }

    // 5. 彩虹风铃卡（真实 ECL 符卡）
    {
        let s = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let (w, img, _) = crate::scenes::build_rainbow_world(0xCAFE);
                (w, img)
            },
            || |_: &mut WorldBody, _: u32| {},
            |f| {
                let mut inp = InputFrame::empty(f);
                inp.actions[0].buttons = BTN_SHOT;
                inp
            },
        );
        print_core_row("rainbow", &s);
    }

    // 6. RL 密弹脚本（dense_9 / dense_12）
    for &(name, density) in &[("dense_9", 9u32), ("dense_12", 12u32)] {
        let src = DENSE_TEMPLATE.replace("__DENSITY__", &density.to_string());
        let img = stg_ecl_compiler::lang::compile(&src, "rl_dense.ecl").expect("rl_dense compile");
        let s = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let w = World::new_game_at(1, 2, 0, Loadout::default(), &img)
                    .expect("dense new_game_at");
                (w, img.clone())
            },
            || |_: &mut WorldBody, _: u32| {},
            |f| {
                let mut inp = InputFrame::empty(f);
                inp.actions[0].buttons = BTN_SHOT;
                inp
            },
        );
        print_core_row(name, &s);
    }

    // 7. 内置 demo boss 段（mark 15）
    {
        let units: Vec<(String, String)> = stg_rl::bundled::bundled_sources("game")
            .ok_or_else(|| "内置 game 包缺失".to_string())?
            .iter()
            .map(|(n, s)| (n.to_string(), s.to_string()))
            .collect();
        let img = stg_ecl_compiler::lang::compile_units(&units)
            .map_err(|errs| format!("game 编译失败: {} 条错误", errs.len()))?;
        let s = measure_core_scene(
            o.warmup,
            o.frames,
            || {
                let w =
                    World::new_game_at(1, 2, 15, Loadout::default(), &img).expect("game mark 15");
                (w, img.clone())
            },
            || |_: &mut WorldBody, _: u32| {},
            |f| {
                let mut inp = InputFrame::empty(f);
                inp.actions[0].buttons = BTN_SHOT;
                inp
            },
        );
        print_core_row("game_m15", &s);
    }

    // 8. 独立测量 copy_into（热态 / 跨 L3 冷流）与 checksum，不污染 step。
    println!();
    bench_copy_and_checksum();
    Ok(())
}

fn bench_copy_and_checksum() {
    let world_sz = std::mem::size_of::<World>();
    let src = World::new(0x1234);
    let mut dst = World::new(0);
    // 热态 copy_into（单对反复拷贝）
    for _ in 0..50 {
        src.copy_into(&mut dst);
    }
    let hot_iters = 500u32;
    let t0 = Instant::now();
    for _ in 0..hot_iters {
        src.copy_into(&mut dst);
        std::hint::black_box(&dst);
    }
    let hot_copy_us = t0.elapsed().as_secs_f64() * 1e6 / hot_iters as f64;

    // 冷流 copy_into（128 个独立 World ≈ 164 MiB > L3，模拟大规模并行 reset 写带宽）
    let n_cold = 128usize;
    let mut pool: Vec<Box<World>> = (0..n_cold).map(|i| World::new(i as u64)).collect();
    let t1 = Instant::now();
    for w in &mut pool {
        src.copy_into(w);
        std::hint::black_box(&**w);
    }
    let cold_copy_us = t1.elapsed().as_secs_f64() * 1e6 / n_cold as f64;
    let cold_bw_gbs = (world_sz as f64 * 2.0) / (cold_copy_us * 1e3); // R+W GB/s

    // checksum
    let sum_iters = 200u32;
    let t2 = Instant::now();
    for _ in 0..sum_iters {
        std::hint::black_box(src.checksum());
    }
    let sum_us = t2.elapsed().as_secs_f64() * 1e6 / sum_iters as f64;

    println!(
        "# memory ops (World = {} B): copy_into hot={:.1} µs | cold(128x={:.0}MiB)={:.1} µs (~{:.1} GB/s R+W) | checksum={:.1} µs",
        world_sz,
        hot_copy_us,
        (n_cold * world_sz) as f64 / (1024.0 * 1024.0),
        cold_copy_us,
        cold_bw_gbs,
        sum_us
    );
}

// ═══════════════════════════════════════════════════════════════════════════
// profile parallel —— 大规模并行扩展曲线（纯核心 vs VecEnv + First-Touch 对比）
// ═══════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParWorkload {
    Default,
    Dense,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParMode {
    All,
    Core,
    VecEnv,
}

struct ParOpts {
    envs: usize,
    steps: usize,
    threads: Vec<usize>,
    warmup: u32,
    cap: usize,
    workload: ParWorkload,
    density: u32,
    mode: ParMode,
}

impl Default for ParOpts {
    fn default() -> Self {
        Self {
            envs: 1024,
            steps: 500,
            threads: vec![1, 2, 4, 8, 14, 28],
            warmup: 160,
            cap: BULLETS_CAP_DEFAULT,
            workload: ParWorkload::Dense,
            density: 9,
            mode: ParMode::All,
        }
    }
}

fn parse_par_opts(args: &[String]) -> Result<ParOpts, String> {
    let mut o = ParOpts::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--envs" => o.envs = parse_usize(args, i, "--envs")?,
            "--steps" => o.steps = parse_usize(args, i, "--steps")?,
            "--warmup" => o.warmup = parse_u32(args, i, "--warmup")?,
            "--cap" => o.cap = parse_usize(args, i, "--cap")?,
            "--density" => o.density = parse_u32(args, i, "--density")?,
            "--threads" => {
                let raw = args
                    .get(i + 1)
                    .ok_or_else(|| "--threads 缺少列表（如 1,2,4,8）".to_string())?;
                let mut list = Vec::new();
                for part in raw.split(',') {
                    let t: usize = part
                        .trim()
                        .parse()
                        .map_err(|_| format!("--threads 无效数字: {part}"))?;
                    if t == 0 {
                        return Err("--threads 必须 > 0".into());
                    }
                    list.push(t);
                }
                if list.is_empty() {
                    return Err("--threads 不能为空".into());
                }
                o.threads = list;
            }
            "--workload" => {
                o.workload = match args.get(i + 1).map(String::as_str) {
                    Some("default") => ParWorkload::Default,
                    Some("dense") => ParWorkload::Dense,
                    other => return Err(format!("--workload 须为 default|dense，得 {other:?}")),
                };
            }
            "--mode" => {
                o.mode = match args.get(i + 1).map(String::as_str) {
                    Some("all") => ParMode::All,
                    Some("core") => ParMode::Core,
                    Some("vecenv") => ParMode::VecEnv,
                    other => return Err(format!("--mode 须为 all|core|vecenv，得 {other:?}")),
                };
            }
            other => return Err(format!("未知参数 {other}")),
        }
        i += 2;
    }
    if o.envs == 0 || o.steps == 0 {
        return Err("--envs 与 --steps 必须 > 0".into());
    }
    Ok(o)
}

fn par_action(w: ParWorkload, step: u32, i: usize) -> u32 {
    match w {
        ParWorkload::Default => {
            (step.wrapping_mul(2654435761) ^ (i as u32).wrapping_mul(40503)) & 0x53
        }
        ParWorkload::Dense => BTN_SHOT,
    }
}

fn build_par_cfg(o: &ParOpts) -> Result<(EnvConfig, EclImage, i32), String> {
    let (units, mark, max_frames, end_on) = match o.workload {
        ParWorkload::Default => {
            let units: Vec<(String, String)> = stg_rl::bundled::bundled_sources("game")
                .ok_or_else(|| "内置 game 包缺失".to_string())?
                .iter()
                .map(|(n, s)| (n.to_string(), s.to_string()))
                .collect();
            (
                units,
                15,
                3600,
                vec![
                    EndOn::PhaseEnded,
                    EndOn::SpellCaptured,
                    EndOn::SpellFailed,
                    EndOn::StageCleared,
                ],
            )
        }
        ParWorkload::Dense => (
            vec![(
                "rl_dense.ecl".to_string(),
                DENSE_TEMPLATE.replace("__DENSITY__", &o.density.to_string()),
            )],
            0,
            u32::MAX,
            Vec::new(),
        ),
    };
    let rl_image = compile(&units).map_err(|e| format!("编译失败:\n{e}"))?;
    let core_image = stg_ecl_compiler::lang::compile_units(&units)
        .map_err(|errs| format!("核心编译失败: {} 条错误", errs.len()))?;
    let cfg = EnvConfig {
        collision_rules: Default::default(),
        images: vec![rl_image],
        starts: vec![Start {
            image: 0,
            mark,
            rank: 2,
            weight: 1.0,
        }],
        frame_skip: 1,
        max_frames,
        warmup_max: 0,
        end_on,
        bullets_cap: o.cap,
        seed: 1,
    };
    Ok((cfg, core_image, mark))
}

fn cmd_profile_parallel(args: &[String]) -> Result<(), String> {
    let o = parse_par_opts(args)?;
    let (cfg, image, mark) = build_par_cfg(&o)?;
    let ws_mb = (o.envs * std::mem::size_of::<World>()) as f64 / (1024.0 * 1024.0);
    println!(
        "# profile parallel (workload={} density={} envs={} World_WS={:.0} MiB steps={} warmup={} cap={})",
        match o.workload {
            ParWorkload::Default => "default",
            ParWorkload::Dense => "dense",
        },
        o.density,
        o.envs,
        ws_mb,
        o.steps,
        o.warmup,
        o.cap
    );

    if matches!(o.mode, ParMode::All | ParMode::Core) {
        println!(
            "\n## 1. Pure stg-core parallel scaling (zero obs, zero CSR, static barrier pool)"
        );
        println!(
            "{:<11} {:>4} {:>11} {:>7} {:>6} {:>9} {:>9} {:>9} {:>6}",
            "first_touch",
            "thr",
            "env_step/s",
            "speedup",
            "eff%",
            "step_p50",
            "step_p99",
            "w_meanµs",
            "imbal"
        );
        println!("{}", "-".repeat(86));
        for &worker_touch in &[false, true] {
            let label = if worker_touch { "worker" } else { "main" };
            let mut base_eps = 0.0f64;
            for &t in &o.threads {
                let threads = t.min(o.envs);
                let r = run_pure_core_parallel(&image, mark, &o, threads, worker_touch);
                if base_eps == 0.0 {
                    base_eps = r.eps;
                }
                let speedup = r.eps / base_eps;
                let eff = speedup * 100.0 / threads as f64;
                println!(
                    "{:<11} {:>4} {:>11.0} {:>6.2}x {:>5.1}% {:>8.1}µ {:>8.1}µ {:>8.1}µ {:>5.2}x",
                    label,
                    threads,
                    r.eps,
                    speedup,
                    eff,
                    r.batch_p50_us,
                    r.batch_p99_us,
                    r.worker_mean_us,
                    r.imbalance
                );
            }
        }
    }

    if matches!(o.mode, ParMode::All | ParMode::VecEnv) {
        println!(
            "\n## 2. VecEnv parallel scaling (ordinary throughput + profiled batch breakdown)"
        );
        println!(
            "{:>4} {:>11} {:>7} {:>6} | {:>8} {:>7} {:>8} {:>6} {:>6} {:>7} | {:>6} {:>6} {:>6} | {:>5} {:>6}",
            "thr",
            "env_step/s",
            "speedup",
            "eff%",
            "ord_µs",
            "prep_µs",
            "par_µs",
            "pref_µ",
            "splt_µ",
            "scat_µs",
            "w_core",
            "w_rst",
            "w_obs",
            "bult",
            "resets"
        );
        println!("{}", "-".repeat(126));
        let mut base_eps = 0.0f64;
        for &t in &o.threads {
            let threads = t.min(o.envs);
            let r = run_vecenv_parallel(&cfg, &o, threads)?;
            if base_eps == 0.0 {
                base_eps = r.eps;
            }
            let speedup = r.eps / base_eps;
            let eff = speedup * 100.0 / threads as f64;
            println!(
                "{:>4} {:>11.0} {:>6.2}x {:>5.1}% | {:>8.1} {:>7.1} {:>8.1} {:>6.1} {:>6.1} {:>7.1} | {:>6.2} {:>6.2} {:>6.2} | {:>5.0} {:>6}",
                threads,
                r.eps,
                speedup,
                eff,
                r.ord_step_us,
                r.prep_us,
                r.par_us,
                r.prefix_us,
                r.split_us,
                r.scatter_us,
                r.w_core_us,
                r.w_reset_us,
                r.w_obs_us,
                r.avg_bullets,
                r.resets
            );
        }
    }

    Ok(())
}

struct PureCoreRes {
    eps: f64,
    batch_p50_us: f64,
    batch_p99_us: f64,
    worker_mean_us: f64,
    imbalance: f64,
}

fn run_pure_core_parallel(
    image: &EclImage,
    mark: i32,
    o: &ParOpts,
    threads: usize,
    worker_first_touch: bool,
) -> PureCoreRes {
    let n = o.envs;
    // 把 [0..n) 均匀切成 `threads` 段
    let mut ranges = Vec::with_capacity(threads);
    let base = n / threads;
    let rem = n % threads;
    let mut cur = 0usize;
    for tid in 0..threads {
        let len = base + usize::from(tid < rem);
        ranges.push(cur..(cur + len));
        cur += len;
    }

    // 主线程首次触页时提前建好全部 World；worker 首次触页则在各自线程内分配构造。
    let mut main_chunks: Vec<Option<Vec<Box<World>>>> = if !worker_first_touch {
        ranges
            .iter()
            .map(|r| {
                Some(
                    r.clone()
                        .map(|i| {
                            World::new_game_at(i as u64 + 1, 2, mark, Loadout::default(), image)
                                .expect("core parallel new_game_at")
                        })
                        .collect(),
                )
            })
            .collect()
    } else {
        (0..threads).map(|_| None).collect()
    };

    let barrier = Arc::new(Barrier::new(threads));
    let mut worker_totals_ns = vec![0u128; threads];
    let mut batch_ns = Vec::with_capacity(o.steps);
    let mut wall = Duration::ZERO;

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(threads);
        for (tid, (range, slot)) in ranges.into_iter().zip(main_chunks.iter_mut()).enumerate() {
            let b = Arc::clone(&barrier);
            let prebuilt = slot.take();
            let steps = o.steps;
            let warmup = o.warmup;
            let wl = o.workload;
            handles.push(scope.spawn(move || {
                let mut worlds: Vec<Box<World>> = match prebuilt {
                    Some(v) => v,
                    None => range
                        .clone()
                        .map(|i| {
                            World::new_game_at(i as u64 + 1, 2, mark, Loadout::default(), image)
                                .expect("core parallel worker new_game_at")
                        })
                        .collect(),
                };
                // 预热
                for s in 0..warmup {
                    for (local_i, w) in worlds.iter_mut().enumerate() {
                        let gid = range.start + local_i;
                        let mut inp = InputFrame::empty(w.frame());
                        inp.actions[0].buttons = par_action(wl, s, gid);
                        stg_core::step::step(w, &TABLES_V0, image, &inp);
                    }
                    b.wait();
                }

                let mut local_batch = if tid == 0 {
                    Vec::with_capacity(steps)
                } else {
                    Vec::new()
                };
                b.wait();
                let t_all = Instant::now();
                let mut work_ns = 0u128;
                for s in 0..steps as u32 {
                    let step_t0 = Instant::now();
                    for (local_i, w) in worlds.iter_mut().enumerate() {
                        let gid = range.start + local_i;
                        let mut inp = InputFrame::empty(w.frame());
                        inp.actions[0].buttons = par_action(wl, warmup + s, gid);
                        stg_core::step::step(w, &TABLES_V0, image, &inp);
                    }
                    work_ns += step_t0.elapsed().as_nanos();
                    b.wait();
                    if tid == 0 {
                        local_batch.push(step_t0.elapsed().as_nanos() as u64);
                    }
                }
                let elapsed = t_all.elapsed();
                std::hint::black_box(&worlds);
                (work_ns, local_batch, elapsed)
            }));
        }
        for (tid, h) in handles.into_iter().enumerate() {
            let (wns, lb, el) = h.join().expect("worker panic");
            worker_totals_ns[tid] = wns;
            if tid == 0 {
                batch_ns = lb;
                wall = el;
            }
        }
    });

    batch_ns.sort_unstable();
    let eps = (o.envs as f64 * o.steps as f64) / wall.as_secs_f64();
    let batch_p50_us = batch_ns[batch_ns.len() / 2] as f64 / 1000.0;
    let batch_p99_us =
        batch_ns[(batch_ns.len() * 99 / 100).min(batch_ns.len() - 1)] as f64 / 1000.0;
    let w_sum: f64 = worker_totals_ns.iter().map(|&x| x as f64).sum();
    let worker_mean_us = w_sum / (threads as f64 * o.steps as f64 * 1000.0);
    let w_min = *worker_totals_ns.iter().min().unwrap_or(&1).max(&1) as f64;
    let w_max = *worker_totals_ns.iter().max().unwrap_or(&1) as f64;
    PureCoreRes {
        eps,
        batch_p50_us,
        batch_p99_us,
        worker_mean_us,
        imbalance: w_max / w_min,
    }
}

struct VecEnvRes {
    eps: f64,
    ord_step_us: f64,
    prep_us: f64,
    par_us: f64,
    prefix_us: f64,
    split_us: f64,
    scatter_us: f64,
    w_core_us: f64,
    w_reset_us: f64,
    w_obs_us: f64,
    avg_bullets: f64,
    resets: u64,
}

fn run_vecenv_parallel(cfg: &EnvConfig, o: &ParOpts, threads: usize) -> Result<VecEnvRes, String> {
    // Pass 1: 普通无探针吞吐
    let mut ve = VecEnv::new(cfg.clone(), o.envs, threads)?;
    let mut buf = OwnedBuffers::new(o.envs, o.cap);
    ve.reset(&mut buf.view())?;
    let mut act = vec![0u32; o.envs];
    for s in 0..o.warmup {
        for (i, a) in act.iter_mut().enumerate() {
            *a = par_action(o.workload, s, i);
        }
        ve.step(&act, &mut buf.view())?;
    }
    let mut bullets_sum = 0u64;
    let mut resets = 0u64;
    let mut step_wall = Duration::ZERO;
    let t0 = Instant::now();
    for s in 0..o.steps as u32 {
        for (i, a) in act.iter_mut().enumerate() {
            *a = par_action(o.workload, o.warmup + s, i);
        }
        let st = Instant::now();
        ve.step(&act, &mut buf.view())?;
        step_wall += st.elapsed();
        bullets_sum += buf.bullets_total.iter().map(|&x| x as u64).sum::<u64>();
        resets += buf.done.iter().filter(|&&d| d != 0).count() as u64;
    }
    let eps = (o.envs as f64 * o.steps as f64) / t0.elapsed().as_secs_f64();
    let ord_step_us = step_wall.as_secs_f64() * 1e6 / o.steps as f64;
    let avg_bullets = bullets_sum as f64 / (o.envs as f64 * o.steps as f64);

    // Pass 2: step_profiled 拆解（减半步数避免过久，保证样本足够）
    let prof_steps = o.steps.min(200);
    let mut ve2 = VecEnv::new(cfg.clone(), o.envs, threads)?;
    ve2.reset(&mut buf.view())?;
    for s in 0..o.warmup {
        for (i, a) in act.iter_mut().enumerate() {
            *a = par_action(o.workload, s, i);
        }
        ve2.step(&act, &mut buf.view())?;
    }
    let mut bp = BatchProfile::default();
    for s in 0..prof_steps as u32 {
        for (i, a) in act.iter_mut().enumerate() {
            *a = par_action(o.workload, o.warmup + s, i);
        }
        bp += ve2.step_profiled(&act, &mut buf.view())?;
    }
    let b_us = |d: Duration| d.as_secs_f64() * 1e6 / prof_steps as f64;
    let calls = prof_steps as f64 * o.envs as f64;
    let w_us = |d: Duration| d.as_secs_f64() * 1e6 / calls;
    let w_obs_d = bp.workers.observation.small
        + bp.workers.observation.lasers
        + bp.workers.observation.items
        + bp.workers.observation.bullets.gather
        + bp.workers.observation.bullets.nearest
        + bp.workers.observation.bullets.reorder
        + bp.workers.observation.bullets.rows;

    Ok(VecEnvRes {
        eps,
        ord_step_us,
        prep_us: b_us(bp.prepare),
        par_us: b_us(bp.parallel_step_observe),
        prefix_us: b_us(bp.prefix),
        split_us: b_us(bp.split),
        scatter_us: b_us(bp.scatter),
        w_core_us: w_us(bp.workers.env.core_step),
        w_reset_us: w_us(bp.workers.env.reset),
        w_obs_us: w_us(w_obs_d),
        avg_bullets,
        resets,
    })
}

// ═══════════════════════════════════════════════════════════════════════════
// 场景辅助（镜像 bench.rs 口径，供 profile core 复用）
// ═══════════════════════════════════════════════════════════════════════════

fn ladder_director(target: usize, with_xform: bool) -> impl FnMut(&mut WorldBody, u32) {
    let template = BulletInit {
        x: Fx::ZERO,
        y: Fx::from_int(200),
        vx: Fx::ZERO,
        vy: Fx::ZERO,
        speed: Fx::ZERO,
        angle: Angle::ZERO,
        ang_vel: 0,
        accel: Fx::ZERO,
        ax: Fx::ZERO,
        ay: Fx::ZERO,
        sprite: 0,
        radius: Fx::from_int(3),
        delay: 0,
        life: 0xFFFF,
        flags: 0,
        grazed_by: 0,
        transform_head: 0xFFFF,
        xform_wait: 0,
        xform_next: 0,
        offscreen_keep_left: 0,
        born_frame: 0,
    };
    let seq = [XformSlot {
        wait: 0,
        op: OP_SET_ANG_VEL,
        _pad: 0,
        args: [96, 0],
    }];
    move |b: &mut WorldBody, frame: u32| {
        let alive = b.view().bullets().iter_alive().count();
        if alive < target {
            let deficit = (target - alive).min(512) as u16;
            let astep = ((65536u32 / deficit.max(2) as u32) as u16) as i16;
            let xform: &[XformSlot] = if with_xform { &seq } else { &[] };
            b.create_bullets_batch(
                template,
                xform,
                deficit,
                Angle((frame.wrapping_mul(7919) & 0xFFFF) as u16),
                astep,
                1,
                Fx::from_raw(16384),
                Fx::ZERO,
            );
        }
    }
}

fn ladder_input(frame: u32) -> InputFrame {
    let mut input = InputFrame::empty(frame);
    input.actions[0].buttons = BTN_SHOT
        | if (frame / 40).is_multiple_of(2) {
            BTN_RIGHT
        } else {
            BTN_LEFT
        };
    input
}

fn mix_director() -> impl FnMut(&mut WorldBody, u32) {
    let bullet = |y: i32, life: u16| BulletInit {
        x: Fx::ZERO,
        y: Fx::from_int(y),
        vx: Fx::ZERO,
        vy: Fx::ZERO,
        speed: Fx::ZERO,
        angle: Angle::ZERO,
        ang_vel: 0,
        accel: Fx::ZERO,
        ax: Fx::ZERO,
        ay: Fx::ZERO,
        sprite: 0,
        radius: Fx::from_int(3),
        delay: 0,
        life,
        flags: 0,
        grazed_by: 0,
        transform_head: 0xFFFF,
        xform_wait: 0,
        xform_next: 0,
        offscreen_keep_left: 0,
        born_frame: 0,
    };
    let enemy = |x: i32| EnemyInit {
        x: Fx::from_int(x),
        y: Fx::from_int(80),
        vx: Fx::ZERO,
        vy: Fx::ZERO,
        dx: Fx::ZERO,
        dy: Fx::ZERO,
        speed: Fx::ZERO,
        angle: Angle::ZERO,
        vel_from_0: 0,
        vel_from_1: 0,
        vel_to_0: 0,
        vel_to_1: 0,
        vel_t: 0,
        vel_dur: 0,
        vel_easing: 0,
        vel_active: 0,
        vel_space: 0,
        vel_touched: 0,
        mv_from_x: Fx::ZERO,
        mv_from_y: Fx::ZERO,
        mv_to_x: Fx::ZERO,
        mv_to_y: Fx::ZERO,
        mv_t: 0,
        mv_dur: 0,
        mv_easing: 0,
        mv_active: 0,
        hp: 5,
        hp_max: 5,
        radius: Fx::from_int(12),
        hurtbox: Fx::from_int(16),
        invuln: 0,
        hit_flash: 0,
        flags: 0,
        sprite: 0,
        anm_state: 0,
        anm_state_frame: 0,
        main_task: 0,
        death_script: 0,
        script_int: [0; stg_core::enemy::ENEMY_INT_SLOTS],
        script_fx: [Fx::ZERO; stg_core::enemy::ENEMY_FX_SLOTS],
        drop_count: stg_core::tables::drop_counts(&TABLES_V0, 1).0,
        score: 100,
    };
    let seq = [XformSlot {
        wait: 0,
        op: OP_SET_ANG_VEL,
        _pad: 0,
        args: [128, 0],
    }];
    move |b: &mut WorldBody, frame: u32| {
        if frame.is_multiple_of(60) {
            let alive = b.view().enemies().iter_alive().count();
            for &ex in [-80i32, 0, 80].iter().skip(alive) {
                b.create_enemy(enemy(ex));
            }
        }
        if frame.is_multiple_of(8) {
            b.create_bullets_batch(
                bullet(100, 300),
                &[],
                10,
                Angle((frame.wrapping_mul(797) & 0xFFFF) as u16),
                6554,
                1,
                Fx::from_int(2),
                Fx::ZERO,
            );
        }
        if frame % 40 == 20 {
            b.create_bullets_batch(
                bullet(150, 400),
                &seq,
                16,
                Angle::ZERO,
                4096,
                1,
                Fx::from_int(1),
                Fx::ZERO,
            );
        }
        if frame % 150 == 145 {
            b.create_field(FieldInit {
                x: Fx::ZERO,
                y: Fx::from_int(224),
                radius: FIELD_RADIUS_FULLSCREEN,
                dmg_per_frame: 0,
                life: 1,
                owner: 0,
                flags: FIELD_CLEAR_BULLETS,
            });
        }
    }
}

fn fill_enemy_grid(w: &mut World) -> Vec<EnemyHandle> {
    let mut handles = Vec::with_capacity(256);
    for row in 0..16i32 {
        for col in 0..16i32 {
            handles.push(w.body.create_enemy(EnemyInit {
                x: Fx::from_int(-180 + col * 24),
                y: Fx::from_int(40 + row * 12),
                vx: Fx::ZERO,
                vy: Fx::ZERO,
                dx: Fx::ZERO,
                dy: Fx::ZERO,
                speed: Fx::ZERO,
                angle: Angle::ZERO,
                vel_from_0: 0,
                vel_from_1: 0,
                vel_to_0: 0,
                vel_to_1: 0,
                vel_t: 0,
                vel_dur: 0,
                vel_easing: 0,
                vel_active: 0,
                vel_space: 0,
                vel_touched: 0,
                mv_from_x: Fx::ZERO,
                mv_from_y: Fx::ZERO,
                mv_to_x: Fx::ZERO,
                mv_to_y: Fx::ZERO,
                mv_t: 0,
                mv_dur: 0,
                mv_easing: 0,
                mv_active: 0,
                hp: 100_000,
                hp_max: 100_000,
                radius: Fx::from_int(12),
                hurtbox: Fx::from_int(16),
                invuln: 0,
                hit_flash: 0,
                flags: 0,
                sprite: 0,
                anm_state: 0,
                anm_state_frame: 0,
                main_task: 0,
                death_script: 0,
                script_int: [0; stg_core::enemy::ENEMY_INT_SLOTS],
                script_fx: [Fx::ZERO; stg_core::enemy::ENEMY_FX_SLOTS],
                drop_count: [0; stg_core::items::ITEM_TYPE_COUNT],
                score: 0,
            }));
        }
    }
    handles
}

fn rearm_enemy_vel(b: &mut WorldBody, handles: &[EnemyHandle], cart: bool, frame: u32) {
    const DUR: u16 = 30;
    const V: Fx = Fx::from_raw(65536);
    if !frame.is_multiple_of(DUR as u32) {
        return;
    }
    let flip = (frame / DUR as u32) % 2 == 1;
    for &h in handles {
        if cart {
            let v = if flip { Fx::ZERO - V } else { V };
            b.set_enemy_vel_cart(h, v, v, DUR, 0);
        } else {
            let a = if flip { Angle(32768) } else { Angle(0) };
            b.set_enemy_vel_polar(h, a, V, DUR, 0);
        }
    }
}

fn parse_usize(args: &[String], i: usize, flag: &str) -> Result<usize, String> {
    args.get(i + 1)
        .ok_or_else(|| format!("{flag} 缺少参数"))?
        .parse()
        .map_err(|_| format!("{flag} 需要非负整数"))
}

fn parse_u32(args: &[String], i: usize, flag: &str) -> Result<u32, String> {
    args.get(i + 1)
        .ok_or_else(|| format!("{flag} 缺少参数"))?
        .parse()
        .map_err(|_| format!("{flag} 需要非负整数"))
}

fn parse_i32(args: &[String], i: usize, flag: &str) -> Result<i32, String> {
    args.get(i + 1)
        .ok_or_else(|| format!("{flag} 缺少参数"))?
        .parse()
        .map_err(|_| format!("{flag} 需要整数"))
}
