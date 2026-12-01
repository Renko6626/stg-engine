import json
import logging
from pathlib import Path
import numpy as np
import pytest
import stg_rl


def make(n=4, threads=2, cap=256, seed=0, **kw):
    img = stg_rl.compile_bundled("game")
    return stg_rl.VecEnv(n, threads, {"game": img}, [stg_rl.Start("game", mark=15)], bullets_cap=cap, seed=seed, **kw)


@pytest.mark.parametrize("summary", [False, True])
def test_bullet_warning_once_per_episode_and_batch(caplog, summary):
    src = (Path(__file__).parents[2] / "stg-harness/scenes/rl_dense.ecl").read_text(encoding="utf-8")
    image = stg_rl.compile_sources([("dense.ecl", src.replace("__DENSITY__", "3"))])
    env = stg_rl.VecEnv(2, 2, {"dense": image}, [stg_rl.Start("dense")],
                        bullets_cap=1, max_frames=8, warmup_max=0, warn_bullet_overflow=True)
    caplog.set_level(logging.WARNING, logger="stg_rl")
    actions = np.zeros(2, dtype=np.uint32)
    near = np.empty(2, dtype=np.float32)
    def step(env):
        if summary:
            return env.step_masked_summary(actions, [True, True], near)
        return env.step(actions)
    env.reset()
    for _ in range(4):
        step(env)
    assert len(caplog.records) == 1
    assert "本批 2 个环境首次超限" in caplog.records[0].message
    for _ in range(4):
        step(env)
    assert np.all(env.buffers["done"] == 3)
    assert len(caplog.records) == 1
    for _ in range(4):
        step(env)
    assert len(caplog.records) == 2  # automatic reset starts a new warning allowance
    env.reset()
    for _ in range(4):
        step(env)
    assert len(caplog.records) == 3  # explicit reset does too

    quiet = stg_rl.VecEnv(2, 2, {"dense": image}, [stg_rl.Start("dense")], bullets_cap=1)
    quiet.reset()
    for _ in range(4):
        step(quiet)
    assert len(caplog.records) == 3


def test_build_info_and_hello():
    info = stg_rl.build_info()
    assert {"version", "engine_ver", "tables_hash", "git_sha"} <= set(info)
    h = json.loads(stg_rl.hello(512))
    assert h["backend"] == f"stg-engine@{info['engine_ver']}"
    assert [t["cap"] for t in h["tables"]] == [1, 512, 256, 64, 1024]
    assert stg_rl.STRIDES == {"player": 36, "bullets": 30, "enemies": 46, "lasers": 48, "items": 18}
    assert stg_rl.EVENT_COLUMNS[0] == "died" and len(stg_rl.EVENT_COLUMNS) == 8


@pytest.mark.parametrize("enemy_x,focus,per_volley", [(0, False, 60), (16, True, 30)])
def test_parallel_shot_damage_and_cadence(tmp_path, enemy_x, focus, per_volley):
    profile_file = tmp_path / "shots.json"
    profile_file.write_text(json.dumps({"offsets_px": [-8, 8], "damage": 30, "interval_frames": 4}))
    source = f"""
    async sub target() {{ set_hurtbox(18fx); loop {{ wait(1); }} }}
    sub main() {{
        _ = spawn_enemy({enemy_x}fx, 312fx, 2000, 0, 0, 0, target);
        _ = spawn_enemy({enemy_x}fx, 240fx, 2000, 0, 0, 0, target);
        loop {{ wait(60); }}
    }}"""
    profile = stg_rl.load_shot_profile(profile_file)
    image = stg_rl.compile_sources([("main.ecl", source)], shot_profile=profile)
    env = stg_rl.VecEnv(1, 1, {"g": image}, [stg_rl.Start("g")], warmup_max=0)
    env.reset()
    buttons = (1 << 4) | ((1 << 6) if focus else 0)
    hp_offset = stg_rl.OFFSETS["enemies"]["hp"][0]
    hp = []
    for _ in range(72):
        b = env.step([buttons])
        row = b["enemies"][0, 0]
        hp.append(int.from_bytes(row[hp_offset:hp_offset + 4], "little", signed=True))
    damage = -np.diff(hp)
    hits = np.flatnonzero(damage > 0)
    assert len(hits) >= 15
    np.testing.assert_array_equal(damage[hits], per_volley)
    np.testing.assert_array_equal(np.diff(hits), 4)
    rear = b["enemies"][0, 1]
    assert int.from_bytes(rear[hp_offset:hp_offset + 4], "little", signed=True) == 2000


def test_enemy_invulnerability_defaults_and_overrides_across_episode_starts(tmp_path):
    source = """
    async sub target() { set_invuln(0); set_hurtbox(100fx); loop { wait(1); } }
    sub main() {
        mark(7);
        _ = spawn_enemy(0fx, 312fx, 2000, 0, 0, 0, target);
        loop { wait(60); }
    }
    """
    (tmp_path / "main.ecl").write_text(source, encoding="utf-8")
    images = {
        "plain": stg_rl.compile_sources([("main.ecl", source)]),
        "protected": stg_rl.compile_dir(tmp_path, force_enemy_invulnerable_by_default=True),
    }
    starts = [stg_rl.Start(name, mark=7) for name in images]
    hp_offset = stg_rl.OFFSETS["enemies"]["hp"][0]
    hit_column = stg_rl.EVENT_COLUMNS.index("shot_hits")

    for override in [False, True, None]:
        env = stg_rl.VecEnv(
            1, 1, images, starts, max_frames=32, warmup_max=16,
            force_enemy_invulnerable=override,
        )
        env.set_start_weights([1, 0])
        b = env.reset()
        env.set_start_weights([0, 1])

        for image in images:
            expected_invulnerable = override if override is not None else image == "protected"
            assert b["frame"][0] > 0
            assert b["enemies_count"][0] == 1
            hits = 0
            for _ in range(31):
                b = env.step([1 << 4])
                hits += int(b["events"][0, hit_column])
            row = b["enemies"][0, 0]
            hp = int.from_bytes(row[hp_offset:hp_offset + 4], "little", signed=True)
            assert (hp == 2000) == expected_invulnerable
            assert (hits == 0) == expected_invulnerable
            b = env.step([0])
            assert b["done"][0] == 3


@pytest.mark.parametrize("override", [False, True, None])
def test_fixed_start_indices_match_separate_envs(override):
    image = stg_rl.compile_bundled("game")
    images = {"game": image}
    starts = [stg_rl.Start("game", mark=10, rank=1), stg_rl.Start("game", mark=15, rank=3)]
    assignments = [0, 1, 0, 1]
    options = dict(max_frames=24, warmup_max=60, seed=5, bullets_cap=256,
                   force_enemy_invulnerable=override)
    fixed = stg_rl.VecEnv(4, 4, images, starts, fixed_start_indices=assignments, **options)
    singles = [stg_rl.VecEnv(2, 1, images, [start], **options) for start in starts]
    fixed.reset()
    for env in singles:
        env.reset()
    rng = np.random.default_rng(5)
    for step in range(96):
        assert fixed.current_start_indices() == assignments
        for group, env in enumerate(singles):
            for local, slot in enumerate(range(group, 4, 2)):
                a, b = fixed.buffers, env.buffers
                assert a["start_index"][slot] == (group if step else 0) and b["start_index"][local] == 0
                for key in ("bullets", "items"):
                    lo, hi = a[key + "_offsets"][slot:slot + 2]
                    left, right = b[key + "_offsets"][local:local + 2]
                    np.testing.assert_array_equal(a[key][lo:hi], b[key][left:right])
                for key in ("enemies", "lasers"):
                    count = a[key + "_count"][slot]
                    assert count == b[key + "_count"][local]
                    np.testing.assert_array_equal(a[key][slot, :count], b[key][local, :count])
                for key in ("frame", "phase", "player", "events", "done", "ep_frames",
                            "warmup_retries", "bullets_total", "bullets_dropped"):
                    np.testing.assert_array_equal(a[key][slot], b[key][local])
        actions = rng.integers(0, 128, size=4, dtype=np.uint32)
        fixed.step(actions)
        for group, env in enumerate(singles):
            env.step(actions[group::2].copy())
    for invalid in ([0], [0, 1, 0, 2], [0, 1, 0, -1]):
        with pytest.raises(ValueError):
            stg_rl.VecEnv(4, 1, images, starts, fixed_start_indices=invalid, **options)


def test_eval_slot_reassignment_matches_fresh_vecenv():
    image = stg_rl.compile_bundled("game")
    images = {"game": image}
    starts = [stg_rl.Start("game", mark=10, rank=1), stg_rl.Start("game", mark=15, rank=3)]
    options = dict(max_frames=24, warmup_max=60, seed=5, bullets_cap=256)
    pool = stg_rl.VecEnv(4, 4, images, starts, **options)
    refs = [stg_rl.VecEnv(2, 1, images, [start], **options) for start in starts]
    pool.reset()
    for env in refs:
        env.reset()

    def compare(slot, group, replica):
        a, b = pool.buffers, refs[group].buffers
        for key in ("bullets", "items"):
            lo, hi = a[key + "_offsets"][slot:slot + 2]
            left, right = b[key + "_offsets"][replica:replica + 2]
            np.testing.assert_array_equal(a[key][lo:hi], b[key][left:right])
        for key in ("enemies", "lasers"):
            count = a[key + "_count"][slot]
            assert count == b[key + "_count"][replica]
            np.testing.assert_array_equal(a[key][slot, :count], b[key][replica, :count])
        for key in ("frame", "phase", "player", "events", "done", "ep_frames",
                    "warmup_retries", "bullets_total", "bullets_dropped"):
            np.testing.assert_array_equal(a[key][slot], b[key][replica])

    pool.reset_eval_slots([3, 0, 2, 1], [0, 1, 0, -1], [1, 0, 0, 0])
    for step in range(6):
        compare(3, 0, 1)
        compare(2, 0, 0)
        compare(0, 1, 0)
        assert pool.buffers["done"][1] == 0
        assert pool.buffers["frame"][1] == 0
        assert pool.buffers["start_index"][1] == -1
        assert np.diff(pool.buffers["bullets_offsets"])[1] == 0
        pool.step([1, 127, 2, 4])
        refs[0].step([2, 4])
        refs[1].step([1, 8])

    # Reassignment to the same seed must forget the previously executed frames,
    # without changing an unselected slot's observation or seed stream.
    refs[1] = stg_rl.VecEnv(2, 1, images, [starts[1]], **options)
    refs[1].reset()
    pool.reset_eval_slots([1, 0, 3], [1, -1, 1], [1, 0, 0])
    for bad in [([2, 2], [0, 1], [0, 0]), ([8], [0], [0]), ([2], [2], [0]),
                ([2], [-2], [0]), ([2], [0], []), ([2], [0], [-1])]:
        with pytest.raises(ValueError):
            pool.reset_eval_slots(*bad)
    for step in range(30):
        compare(2, 0, 0)
        compare(1, 1, 1)
        compare(3, 1, 0)
        assert pool.buffers["done"][0] == 0
        pool.step([127, 8, 2, 1])
        refs[0].step([2, 4])
        refs[1].step([1, 8])


def test_reset_step_shapes_and_done():
    env = make()
    b = env.reset()
    assert b["player"].shape == (4, 36) and b["bullets"].shape == (4 * 256, 30)
    seen = set()
    rng = np.random.default_rng(0)
    for _ in range(600):
        env.step(rng.integers(0, 128, size=4, dtype=np.uint32))
        seen |= set(np.unique(b["done"]).tolist())
        assert b["bullets_offsets"][0] == 0 and np.all(np.diff(b["bullets_offsets"]) >= 0)
    assert seen & {1, 2, 3}, "600 步随机动作应结束过至少一局"


def test_decode_with_stgagent_matches_offsets():
    schema = pytest.importorskip("stgagent.schema")
    env = make(n=2)
    b = env.reset()
    for _ in range(120):
        env.step(np.zeros(2, dtype=np.uint32))
    hello = schema.parse_hello(stg_rl.hello(256).encode())
    t = hello.table_by_name("bullets")
    n = int(b["bullets_offsets"][-1])
    if n == 0:
        pytest.skip("此刻场上无弹")
    rows = np.frombuffer(b["bullets"][:n].tobytes(), dtype=t.dtype)
    off = stg_rl.OFFSETS["bullets"]["x"][0]
    manual = np.frombuffer(b["bullets"][:n, off:off + 4].tobytes(), dtype="<i4")
    assert np.array_equal(rows["x"], manual)


def test_errors():
    img = stg_rl.compile_bundled("game")
    with pytest.raises(ValueError):
        stg_rl.VecEnv(2, 1, {"game": img}, [stg_rl.Start("nope")])
    with pytest.raises(ValueError):
        stg_rl.VecEnv(2, 1, {"game": img}, [stg_rl.Start("game", mark=999)])
    with pytest.raises(stg_rl.CompileError) as ei:
        stg_rl.compile_sources([("bad.ecl", "sub main( {")])
    assert "bad.ecl" in str(ei.value)
    bad = stg_rl.alloc_buffers(2, 128, backend="numpy")
    with pytest.raises(ValueError):
        stg_rl.VecEnv(2, 1, {"game": img}, [stg_rl.Start("game", mark=15)], bullets_cap=256, buffers=bad)
    with pytest.raises(ValueError):
        stg_rl.hello(0)


def test_writes_land_in_caller_buffer():
    """正常分配的缓冲：step 后写入必须落到调用方缓冲（非全零）。"""
    env = make()
    b = env.reset()
    for _ in range(10):
        env.step(np.zeros(4, dtype=np.uint32))
    assert np.any(b["player"] != 0), "player 写入应落到调用方缓冲"


def test_readonly_buffer_raises_valueerror():
    """只读缓冲 ⇒ ValueError（不是 PanicException；PanicException 继承 BaseException，抓不住）。"""
    img = stg_rl.compile_bundled("game")
    bad = stg_rl.alloc_buffers(2, 256, backend="numpy")
    bad["done"].setflags(write=False)
    env = stg_rl.VecEnv(2, 1, {"game": img}, [stg_rl.Start("game", mark=15)],
                        bullets_cap=256, buffers=bad)
    with pytest.raises(ValueError):
        env.reset()


def test_aliased_buffers_raise_valueerror():
    """两个键指向同一数组 ⇒ ValueError（numpy 动态借用检查以 ValueError 表现，不 panic）。"""
    img = stg_rl.compile_bundled("game")
    bad = stg_rl.alloc_buffers(2, 256, backend="numpy")
    bad["phase"] = bad["frame"]  # 同一 uint32 数组挂两个键
    env = stg_rl.VecEnv(2, 1, {"game": img}, [stg_rl.Start("game", mark=15)],
                        bullets_cap=256, buffers=bad)
    with pytest.raises(ValueError):
        env.reset()


def test_noncontiguous_buffer_raises_valueerror():
    """行跨步（非 C 连续）缓冲区 ⇒ 构造期 ValueError，绝不静默拷贝。"""
    img = stg_rl.compile_bundled("game")
    n = 2
    bad = stg_rl.alloc_buffers(n, 256, backend="numpy")
    bad["player"] = np.zeros((2 * n, 36), np.uint8)[::2]  # 形状/dtype/size 都对，但非连续
    with pytest.raises(ValueError):
        stg_rl.VecEnv(n, 1, {"game": img}, [stg_rl.Start("game", mark=15)],
                      bullets_cap=256, buffers=bad)


def test_negative_args_raise_valueerror():
    """负数 usize/u64 参数 ⇒ ValueError（包装层拦截，而非 Rust 的 OverflowError）。"""
    with pytest.raises(ValueError):
        stg_rl.hello(-1)
    img = stg_rl.compile_bundled("game")
    with pytest.raises(ValueError):
        stg_rl.VecEnv(-1, 1, {"game": img}, [stg_rl.Start("game", mark=15)])


def test_torch_backend_matches_numpy():
    """torch 缓冲（CPU、pin=False）与 numpy 路径逐缓冲一致，且写入落在调用方张量。"""
    pytest.importorskip("torch")
    img = stg_rl.compile_bundled("game")
    starts = [stg_rl.Start("game", mark=15)]
    tb = stg_rl.alloc_buffers(4, 256, backend="torch", pin=False)
    nb = stg_rl.alloc_buffers(4, 256, backend="numpy")
    te = stg_rl.VecEnv(4, 2, {"game": img}, starts, bullets_cap=256, seed=3, buffers=tb)
    ne = stg_rl.VecEnv(4, 2, {"game": img}, starts, bullets_cap=256, seed=3, buffers=nb)
    te.reset()
    ne.reset()
    acts = np.zeros(4, dtype=np.uint32)
    for _ in range(40):
        te.step(acts)
        ne.step(acts)
    for key in ("frame", "phase", "done", "bullets_offsets", "player", "bullets"):
        assert np.array_equal(tb[key].numpy(), nb[key]), key
    assert tb["player"].abs().sum().item() > 0, "写入应落在调用方 torch 张量"


def test_lasers_rows_populated():
    """带激光的最小场景：step 后 lasers_count > 0，且行里 half_h 等列可读。"""
    src = """
sub main() {
    loop {
        _ = laser(4, 0.0fx, 100.0fx, 90deg, 500.0fx, 32.0fx, 30, 120, 16);
        wait(60);
    }
}
"""
    img = stg_rl.compile_sources([("laser.ecl", src)])
    env = stg_rl.VecEnv(1, 1, {"laser": img}, [stg_rl.Start("laser")],
                        bullets_cap=32, warmup_max=0, seed=0)
    b = env.reset()
    for _ in range(5):
        env.step(np.zeros(1, dtype=np.uint32))
    assert int(b["lasers_count"][0]) > 0, "step 后应有激光行"
    assert b["lasers"].shape == (1, stg_rl.CAPS["lasers"], stg_rl.STRIDES["lasers"])
    row = b["lasers"][0, 0]
    off = stg_rl.OFFSETS["lasers"]["half_h"][0]
    half_h = int(np.frombuffer(row[off:off + 4].tobytes(), dtype="<i4")[0])
    assert half_h == 16 * 65536, "half_h = width/2 = 16px（Q16.16）"
    assert row[stg_rl.OFFSETS["lasers"]["state"][0]] in (0, 1, 2)


def test_caps_and_strides_come_from_native():
    """Python 缓冲布局的容量与 stride 取自原生模块（不与 Rust 常量各写一份）。"""
    assert stg_rl.CAPS == {"enemies": 256, "lasers": 64, "items": 1024,
                           "bullets_default": 1024, "bullets_max": 8192}
    b = stg_rl.alloc_buffers(3, 128, backend="numpy")
    assert b["enemies"].shape == (3, stg_rl.CAPS["enemies"], stg_rl.STRIDES["enemies"])
    assert b["lasers"].shape == (3, stg_rl.CAPS["lasers"], stg_rl.STRIDES["lasers"])
    assert b["items"].shape == (3 * stg_rl.CAPS["items"], stg_rl.STRIDES["items"])
    assert b["bullets"].shape == (3 * 128, stg_rl.STRIDES["bullets"])


def test_hit_radius_extra_per_env_and_validation():
    """判定点写口：env 0 追加 3 px，观测里的 hit_radius 列跟着变、跨 reset 保持；长度 / 数值不合法报 ValueError。"""
    env = make()
    b = env.reset()
    base = b["player"][0].copy()
    env.set_hit_radius_extra(np.array([3.0, 0.0, 0.0, 0.0]))
    env.step(np.zeros(4, dtype=np.uint32))
    hit = lambda i: int(np.frombuffer(b["player"][i, 8:12].tobytes(), dtype="<i4")[0])
    base_hit = int(np.frombuffer(base[8:12].tobytes(), dtype="<i4")[0])
    assert hit(0) == base_hit + 3 * 65536 and hit(1) == base_hit
    env.reset()
    assert hit(0) == base_hit + 3 * 65536, "新局照样生效"
    with pytest.raises(ValueError):
        env.set_hit_radius_extra([1.0])
    with pytest.raises(ValueError):
        env.set_hit_radius_extra([float("nan"), 0, 0, 0])



def test_current_start_indices_follow_reset_and_preserve_terminal_start():
    img = stg_rl.compile_bundled("game")
    env = stg_rl.VecEnv(4, 2, {"game": img},
                        [stg_rl.Start("game", mark=10), stg_rl.Start("game", mark=15)],
                        warmup_max=0, max_frames=1, bullets_cap=256)
    env.set_start_weights([0, 1])
    b = env.reset()
    assert env.current_start_indices() == [1] * 4
    assert b["start_index"].tolist() == [0] * 4
    assert env.current_start_indices() == [1] * 4
    env.set_start_weights([1, 0])
    env.step(np.zeros(4, dtype=np.uint32))
    assert np.all(b["done"] != 0)
    assert b["start_index"].tolist() == [1] * 4
    assert env.current_start_indices() == [0] * 4


@pytest.mark.parametrize("mode,enabled,want", [
    ("LEGACY", True, 0), ("MODERN", True, 1), ("MODERN", False, 0),
])
def test_collision_configuration_reaches_native_environment(mode, enabled, want):
    image = stg_rl.compile_sources([("graze.ecl", """
sub main() {
    _ = fire(0, 0, 35fx, 384fx, 0fx, 0deg, none, none);
    loop { wait(1); }
}
""")])
    env = stg_rl.VecEnv(1, 1, {"test": image}, [stg_rl.Start("test")],
                       warmup_max=0, collision_mode=mode, graze_enabled=enabled)
    for _ in range(2):
        env.reset()
        count = sum(int(env.step(np.zeros(1, dtype=np.uint32))["events"][0, 1]) for _ in range(5))
        assert count == want
    with pytest.raises(ValueError, match="collision_mode"):
        stg_rl.VecEnv(1, 1, {"test": image}, [stg_rl.Start("test")], collision_mode="INVALID")


def test_step_masked_freezes_ready_observation_after_terminal():
    env = make(n=2, max_frames=2, warmup_max=0)
    reference = make(n=2, max_frames=2, warmup_max=0)
    actions = np.zeros(2, dtype=np.uint32)
    env.reset()
    reference.reset()
    for _ in range(2):
        env.step(actions)
        reference.step(actions)
    assert env.buffers["done"][0] == 3

    def observation(buf):
        fixed = ("player", "enemies", "enemies_count", "lasers", "lasers_count",
                 "frame", "phase", "bullets_total", "bullets_dropped")
        out = {k: buf[k][0].copy() for k in fixed}
        for key in ("bullets", "items"):
            start, stop = buf[key + "_offsets"][:2]
            out[key] = buf[key][start:stop].copy()
        return out

    expected = observation(env.buffers)
    for _ in range(3):
        buf = env.step_masked(actions, [False, True])
        assert buf["done"][0] == 0
        assert not buf["events"][0].any()
        assert buf["ep_frames"][0] == 0
        for k, value in observation(buf).items():
            np.testing.assert_array_equal(value, expected[k])
    assert buf["ep_frames"][1] == 1
    with pytest.raises(ValueError):
        env.step_masked(actions, [True])
    env.step(actions)
    reference.step(actions)
    for k, value in observation(env.buffers).items():
        np.testing.assert_array_equal(value, observation(reference.buffers)[k])


@pytest.mark.parametrize("fused_norm", [False, True])
def test_summary_masked_matches_full_ticks_and_rematerializes_entities(fused_norm):
    dense = (Path(__file__).parents[2] / "stg-harness/scenes/rl_dense.ecl").read_text(encoding="utf-8")
    image = stg_rl.compile_sources([("dense.ecl", dense.replace("__DENSITY__", "3"))])
    args = (4, 2, {"dense": image}, [stg_rl.Start("dense")])
    opts = dict(bullets_cap=8, max_frames=12, warmup_max=0, seed=42)
    ref, compact = [stg_rl.VecEnv(*args, **opts) for _ in range(2)]
    ref.reset()
    compact.reset()
    near = np.empty(4, dtype=np.float32)
    a = np.zeros(4, dtype=np.uint32)
    summary_keys = ("player", "frame", "phase", "events", "done", "ep_frames",
                    "warmup_retries", "start_index", "bullets_total", "bullets_dropped")

    def compare_full(expected, actual):
        for k in summary_keys + ("bullets_offsets", "items_offsets", "enemies_count", "lasers_count"):
            np.testing.assert_array_equal(actual[k], expected[k])
        for key in ("bullets", "items"):
            count = expected[key + "_offsets"][-1]
            np.testing.assert_array_equal(actual[key][:count], expected[key][:count])
        for key in ("enemies", "lasers"):
            for i, count in enumerate(expected[key + "_count"]):
                np.testing.assert_array_equal(actual[key][i, :count], expected[key][i, :count])

    def fx(rows, table, field):
        off = stg_rl.OFFSETS[table][field][0]
        return rows[..., off:off + 4].copy().view("<i4").squeeze(-1).astype(np.float32) / np.float32(65536)

    saw_drop = saw_done = False
    for t in range(60):
        mask = np.array([t % 3 != 2, True, t % 2 == 0, t % 4 == 0])
        a[:] = [0, t % 2, 0, 0]
        expected = ref.step_masked(a, mask)
        if t % 3 == 2:
            compare_full(expected, compact.step_masked(a, mask))
        else:
            actual = compact.step_masked_summary(a, mask, near, fused_norm=fused_norm)
            for k in summary_keys:
                np.testing.assert_array_equal(actual[k], expected[k])
            player_x, player_y, hit_r = (fx(expected["player"], "player", k)
                                        for k in ("x", "y", "hit_radius"))
            for i in range(4):
                lo, hi = expected["bullets_offsets"][i:i + 2]
                rows = expected["bullets"][lo:hi]
                flags = rows[:, stg_rl.OFFSETS["bullets"]["flags"][0]]
                rows = rows[(flags & 1) != 0]
                if not len(rows) or not mask[i] or expected["start_index"][i] < 0:
                    assert np.isinf(near[i])
                    continue
                dx = fx(rows, "bullets", "x") - player_x[i]
                dy = fx(rows, "bullets", "y") - player_y[i]
                # Emulate the CPU norm's fused second square with an exact
                # float64 intermediate, rounded once to float32.
                d2 = ((dy.astype(np.float64)**2 + (dx * dx).astype(np.float64)).astype(np.float32)
                      if fused_norm else dx * dx + dy * dy)
                edge = np.min(np.sqrt(d2) - fx(rows, "bullets", "radius") - hit_r[i])
                assert near[i] == edge
        saw_drop |= np.any(expected["bullets_dropped"] > 0)
        saw_done |= np.any(expected["done"] != 0)
        if t in (22, 40):
            starts = [0, -1] if t == 22 else [0, 0]
            compare_full(ref.reset_eval_slots([1, 3], starts, [2, 3]),
                         compact.reset_eval_slots([1, 3], starts, [2, 3]))
    assert saw_drop and saw_done
    compare_full(ref.step(a), compact.step(a))

    # Reject invalid output instead of silently allocating a separate array.
    wrong = np.empty(4, dtype=np.float64)
    with pytest.raises(ValueError):
        compact.step_masked_summary(a, mask, wrong)
    wrong = np.empty(8, dtype=np.float32)[::2]
    with pytest.raises(ValueError):
        compact.step_masked_summary(a, mask, wrong)
    wrong = np.empty(4, dtype=np.float32)
    wrong.flags.writeable = False
    with pytest.raises(ValueError):
        compact.step_masked_summary(a, mask, wrong)
