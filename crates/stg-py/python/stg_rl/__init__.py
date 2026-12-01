"""stg_rl —— stg-engine 强化学习批量 env（spec docs/archive/specs/2026-09-15-stg-rl-env-design.md）。

单进程：Rust 专属 rayon 池批量 step，写入本包分配的缓冲。**不要**再套 gymnasium AsyncVectorEnv /
SB3 SubprocVecEnv / make_vec_env —— 那会把整个 env 复制进子进程，吃掉全部性能。
训练侧请设置 torch.set_num_threads，避免与 rayon 抢核。

注意事项：
- **`step(actions)` 的 torch 张量须在 CPU**：GPU/CUDA 张量请先 `.cpu()`（`.numpy()` 只支持 CPU 张量）。
- **`step` 期间不得有其他 Python 线程写同一组缓冲**：`step` 会释放 GIL，Rust 借走全部缓冲切片；
  并发写属数据竞争（Python 侧的 numpy 借用检查只挡同线程别名，不挡跨线程写入）。多线程采样的正确
  做法是每个线程持有自己的 `VecEnv` 与缓冲。
"""
from __future__ import annotations
from dataclasses import dataclass
from pathlib import Path
import json
import logging
import numpy as np
from . import _native
from ._native import CompileError, Image, ShotProfile, build_info, bundled_sources, event_columns

EVENT_COLUMNS = tuple(event_columns())
STRIDES = {name: stride for name, stride, _ in _native.layout_tables()}
OFFSETS = {name: {f: (off, ty) for f, off, ty in fields} for name, _, fields in _native.layout_tables()}
CAPS = dict(_native.caps())
ENEMIES_CAP, LASERS_CAP, ITEMS_CAP = CAPS["enemies"], CAPS["lasers"], CAPS["items"]
_END_ON = ("phase_ended", "spell_captured", "spell_failed", "stage_cleared")
_LOG = logging.getLogger(__name__)


def hello(bullets_cap: int = 1024) -> str:
    # `usize` 参数在 Rust 侧对负数抛 OverflowError；按 spec §3「配置错误抛 ValueError」先在
    # Python 包装层拦下（负数 ⇒ ValueError，而不是 OverflowError）。
    if isinstance(bullets_cap, int) and not isinstance(bullets_cap, bool) and bullets_cap < 0:
        raise ValueError(f"bullets_cap 必须 >= 0，得 {bullets_cap}")
    return _native.hello(bullets_cap)


def load_shot_profile(path) -> ShotProfile:
    """读取经典训练机体的平行直射 JSON 配置。弹速、半径沿用内建直射弹。"""
    data = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.keys() != {"offsets_px", "damage", "interval_frames"}:
        raise ValueError(f"{path}: expected offsets_px, damage and interval_frames")
    offsets = data["offsets_px"]
    if (not isinstance(offsets, list) or any(type(x) is not int for x in offsets)
            or type(data["damage"]) is not int or type(data["interval_frames"]) is not int):
        raise ValueError(f"{path}: shot offsets, damage and interval must be integers")
    try:
        return _native.parallel_shot_profile(**data)
    except (ValueError, OverflowError) as exc:
        raise ValueError(f"{path}: {exc}") from exc


def compile_sources(
    units, *, shot_profile: ShotProfile | None = None,
    force_enemy_invulnerable_by_default: bool = False,
) -> Image:
    return _native.compile_sources(
        [(str(n), str(s)) for n, s in units], shot_profile, force_enemy_invulnerable_by_default,
    )


def compile_dir(
    path, *, shot_profile: ShotProfile | None = None,
    force_enemy_invulnerable_by_default: bool = False,
) -> Image:
    files = sorted(Path(path).glob("*.ecl"), key=lambda p: p.name)
    if not files:
        raise ValueError(f"no .ecl files in {path}")
    return compile_sources(
        [(p.name, p.read_text(encoding="utf-8")) for p in files],
        shot_profile=shot_profile,
        force_enemy_invulnerable_by_default=force_enemy_invulnerable_by_default,
    )


def compile_bundled(
    pack: str = "game", *, shot_profile: ShotProfile | None = None,
    force_enemy_invulnerable_by_default: bool = False,
) -> Image:
    return compile_sources(
        bundled_sources(pack), shot_profile=shot_profile,
        force_enemy_invulnerable_by_default=force_enemy_invulnerable_by_default,
    )


@dataclass
class Start:
    image: str
    mark: int = 0
    rank: int = 2
    weight: float = 1.0


def _layout(n: int, cap: int):
    """(键, 扁平长度, dtype, 视图形状)。与 Rust vec_env::buffer_sizes 一一对应；
    stride 与容量一律取自 `_native`（STRIDES / CAPS），不在 Python 侧各写一份。"""
    _S = STRIDES
    return [
        ("frame", n, np.uint32, (n,)), ("phase", n, np.uint32, (n,)),
        ("player", n * _S["player"], np.uint8, (n, _S["player"])),
        ("enemies", n * ENEMIES_CAP * _S["enemies"], np.uint8, (n, ENEMIES_CAP, _S["enemies"])),
        ("enemies_count", n, np.int32, (n,)),
        ("lasers", n * LASERS_CAP * _S["lasers"], np.uint8, (n, LASERS_CAP, _S["lasers"])),
        ("bullets", n * cap * _S["bullets"], np.uint8, (n * cap, _S["bullets"])),
        ("bullets_offsets", n + 1, np.int32, (n + 1,)),
        ("items", n * ITEMS_CAP * _S["items"], np.uint8, (n * ITEMS_CAP, _S["items"])),
        ("items_offsets", n + 1, np.int32, (n + 1,)),
        ("lasers_count", n, np.int32, (n,)), ("bullets_total", n, np.int32, (n,)), ("bullets_dropped", n, np.int32, (n,)),
        ("events", n * len(EVENT_COLUMNS), np.int32, (n, len(EVENT_COLUMNS))), ("done", n, np.uint8, (n,)),
        ("ep_frames", n, np.int32, (n,)), ("warmup_retries", n, np.int32, (n,)), ("start_index", n, np.int32, (n,)),
    ]


def alloc_buffers(num_envs: int, bullets_cap: int = 1024, backend: str = "torch", pin: bool = True) -> dict:
    """返回 {键: 形状化数组}。backend="torch" ⇒ torch 张量（pin=True 时 pinned）；"numpy" ⇒ numpy 数组。"""
    out = {}
    for key, flat, dt, shape in _layout(num_envs, bullets_cap):
        if backend == "torch":
            try:
                import torch
            except ImportError as e:
                raise ImportError("backend='torch' 需要安装 torch；测试 / CPU 调试请用 backend='numpy'") from e
            t = torch.from_numpy(np.zeros(flat, dtype=dt))
            out[key] = (t.pin_memory() if pin else t).reshape(shape)
        elif backend == "numpy":
            out[key] = np.zeros(flat, dtype=dt).reshape(shape)
        else:
            raise ValueError(f"unknown backend {backend!r}")
    return out


def _flat_numpy(buffers: dict, n: int, cap: int) -> dict:
    flat = {}
    for key, length, dt, _ in _layout(n, cap):
        if key not in buffers:
            raise ValueError(f"buffers 缺少键 {key!r}")
        a = buffers[key]
        a = a.numpy() if hasattr(a, "numpy") and not isinstance(a, np.ndarray) else a
        # 先在**原始数组**上校验：`reshape(-1)` 对行跨步 / 转置等非 C 连续数组会静默拷成新数组、
        # 绕过连续性检查，Rust 写入副本而调用方缓冲永不更新（比抛错更危险的静默错误）。
        if a.dtype != dt or a.size != length or not a.flags["C_CONTIGUOUS"]:
            raise ValueError(f"buffer {key!r}: 需要 {np.dtype(dt)}×{length} 连续数组，得 {a.dtype}×{a.size}")
        orig = a
        a = a.reshape(-1)
        # 防任何残余拷贝路径：reshape 后必须仍与原始数组共享内存。
        if not np.shares_memory(a, orig):
            raise ValueError(f"buffer {key!r}: reshape 产生拷贝，写入不会落到调用方缓冲")
        flat[key] = a
    return flat


class VecEnv:
    def __init__(self, num_envs: int, threads: int, images: dict, starts: list, frame_skip: int = 1,
                 max_frames: int = 3600, warmup_max: int = 120, end_on=_END_ON, bullets_cap: int = 1024,
                 seed: int = 0, buffers: dict | None = None, *, warn_bullet_overflow: bool = False,
                 collision_mode: str = "LEGACY", graze_enabled: bool = True,
                 force_enemy_invulnerable: bool | None = None, fixed_start_indices: list[int] | None = None):
        # `usize`/`u64` 参数对负数在 Rust 侧抛 OverflowError；按 spec §3 先在包装层拦成 ValueError。
        for name, v in (("num_envs", num_envs), ("threads", threads), ("frame_skip", frame_skip),
                        ("max_frames", max_frames), ("warmup_max", warmup_max),
                        ("bullets_cap", bullets_cap), ("seed", seed)):
            if v < 0:
                raise ValueError(f"{name} 必须 >= 0，得 {v}")
        if fixed_start_indices is not None:
            fixed_start_indices = list(fixed_start_indices)
            if len(fixed_start_indices) != num_envs or any(i < 0 or i >= len(starts) for i in fixed_start_indices):
                raise ValueError("fixed_start_indices must contain one valid start index per env")
        names = list(images)
        for s in starts:
            if s.image not in images:
                raise ValueError(f"Start.image {s.image!r} 不在 images 里")
        self.num_envs, self.bullets_cap = num_envs, bullets_cap
        self._native = _native.NativeVecEnv(
            num_envs, threads, [images[k] for k in names],
            [(names.index(s.image), s.mark, s.rank, float(s.weight)) for s in starts],
            frame_skip, max_frames, warmup_max, list(end_on), bullets_cap, seed,
            collision_mode, graze_enabled, force_enemy_invulnerable, fixed_start_indices=fixed_start_indices)
        self.buffers = buffers if buffers is not None else alloc_buffers(num_envs, bullets_cap, backend="numpy")
        self._flat = _flat_numpy(self.buffers, num_envs, bullets_cap)
        # Host-only diagnostics: no allocation or array scan per step when disabled.
        self._bullet_warned = np.zeros(num_envs, dtype=np.bool_) if warn_bullet_overflow else None

    def reset(self) -> dict:
        self._native.reset(self._flat)
        if self._bullet_warned is not None:
            self._bullet_warned.fill(False)
            self._warn_bullet_overflow()
        return self.buffers

    def reset_eval_slots(self, slots, start_indices, replica_ids) -> dict:
        """Cold-reset selected physical slots; start index -1 parks a slot.

        Each replica uses the same seed as its index in a freshly reset
        fixed-start VecEnv. Unselected slots keep their state and observations.
        """
        slots = list(slots)
        start_indices = list(start_indices)
        replica_ids = list(replica_ids)
        if any(i < 0 or i >= self.num_envs for i in slots):
            raise ValueError("invalid slot index")
        if any(i < 0 or i > 0xffffffff for i in replica_ids):
            raise ValueError("invalid replica id")
        self._native.reset_eval_slots(slots, start_indices, replica_ids, self._flat)
        if self._bullet_warned is not None:
            self._bullet_warned[slots] = False
            self._warn_bullet_overflow()
        return self.buffers

    def step(self, actions) -> dict:
        a = actions.numpy() if hasattr(actions, "numpy") and not isinstance(actions, np.ndarray) else actions
        self._native.step(np.ascontiguousarray(a, dtype=np.uint32).reshape(-1), self._flat)
        if self._bullet_warned is not None:
            # done belongs to the old episode; returned observations already belong to the new one.
            self._bullet_warned[self._flat["done"] != 0] = False
            self._warn_bullet_overflow()
        return self.buffers

    def step_masked(self, actions, active) -> dict:
        """Step selected slots; inactive slots keep their ready observations and emit no events/done."""
        a = actions.numpy() if hasattr(actions, "numpy") and not isinstance(actions, np.ndarray) else actions
        m = active.numpy() if hasattr(active, "numpy") and not isinstance(active, np.ndarray) else active
        self._native.step_masked(np.ascontiguousarray(a, dtype=np.uint32).reshape(-1),
                                 np.ascontiguousarray(m, dtype=np.bool_).reshape(-1), self._flat)
        if self._bullet_warned is not None:
            self._bullet_warned[self._flat["done"] != 0] = False
            self._warn_bullet_overflow()
        return self.buffers

    def step_masked_summary(self, actions, active, near_edge, *, fused_norm: bool = True) -> dict:
        """Step selected slots without encoding heavy observations.

        The caller supplies a writable contiguous float32 array of shape
        (num_envs,) for nearest collidable bullet edge distances. Inactive
        rows return +inf. Player/frame/phase, transition statistics and
        bullet totals are current; other entity buffers and CSR offsets
        remain stale until a full step or reset. Fused norm matches the
        two-coordinate CPU PyTorch norm; CUDA's separate-lane reduction uses
        fused_norm=False.
        """
        a = actions.numpy() if hasattr(actions, "numpy") and not isinstance(actions, np.ndarray) else actions
        m = active.numpy() if hasattr(active, "numpy") and not isinstance(active, np.ndarray) else active
        near = near_edge.numpy() if hasattr(near_edge, "numpy") and not isinstance(near_edge, np.ndarray) else near_edge
        if not isinstance(near, np.ndarray) or near.dtype != np.float32 or near.shape != (self.num_envs,):
            raise ValueError("near_edge must be a float32 array of shape (num_envs,)")
        self._native.step_masked_summary(np.ascontiguousarray(a, dtype=np.uint32).reshape(-1),
                                 np.ascontiguousarray(m, dtype=np.bool_).reshape(-1), near, self._flat, fused_norm)
        if self._bullet_warned is not None:
            self._bullet_warned[self._flat["done"] != 0] = False
            self._warn_bullet_overflow()
        return self.buffers

    def _warn_bullet_overflow(self) -> None:
        totals = self._flat["bullets_total"]
        first = (totals > self.bullets_cap) & ~self._bullet_warned
        if not first.any():
            return
        self._bullet_warned[first] = True
        _LOG.warning(
            "弹数超过观测上限：本批 %d 个环境首次超限，最多 %d 颗，上限 %d，观测省略 %d 颗；世界仍模拟全部弹。",
            int(first.sum()), int(totals[first].max()), self.bullets_cap,
            int(self._flat["bullets_dropped"][first].sum(dtype=np.int64)),
        )

    def set_start_weights(self, weights) -> None:
        self._native.set_start_weights([float(w) for w in weights])

    def current_start_indices(self) -> list[int]:
        """当前各 env 新一局所选起点索引；与 start_index 输出列（刚结束一局）语义不同。"""
        return self._native.current_start_indices()

    def set_hit_radius_extra(self, px) -> None:
        """每个 env 追加的中弹判定半径（px，长度 = env 数，|x| ≤ 1024；负值即缩小）。
        当前局立即生效，此后每次自动 reset 都按「角色表值 + extra」重设，直到再改；全 0 = 恢复表值、逐位同旧行为。
        用途：RL 训练的「判定点随机增大」（每局抽一个对模型不可见的余量）。"""
        a = px.tolist() if hasattr(px, "tolist") else px
        self._native.set_hit_radius_extra([float(x) for x in a])
