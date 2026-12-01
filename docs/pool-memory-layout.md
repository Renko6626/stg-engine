# 池内存布局：SoA 与缓存精算

面向：池框架 / 相位循环 / 性能调优。相关：`define_pool!`（stg-derive）、D2 / §3.1 / I7、`step.rs` 尺寸哨兵。

---

## 0. SoA 布局原则

`define_pool!` 为每个实体字段展开一条定长数组（Structure of Arrays），而非 AoS：

```rust
struct BulletPool {
    x:  [Fx; 8192],
    y:  [Fx; 8192],
    vx: [Fx; 8192], vy: [Fx; 8192],
    // ... 其余字段各一条
    generation: [u16; 8192], alive: [u64; 128],
}
```

**收益**：每个相位只触碰所需字段子集（缓存行 64 B 满载 16 个 `Fx`）、便于自动向量化、字段级 Checksum 整条数组遍历天然跳过 padding、与多端视图零拷贝对齐。

## 1. 当前数据尺寸（ENGINE_VER 39 实测）

下表与 `crates/stg-core/src/step.rs` 中的 `world_size_sentinel` / `pool_size_sentinel_guards_the_layout_doc_account` 同源（`size_of` 实测值，已含 `gen: u16×cap` 与 `alive: u64×⌈cap/64⌉`）：

| 组件 | cap | 每槽净字节 | 总量（B） | 备注 |
|---|---:|---:|---:|---|
| `BulletPool` | 8192 | 58 | **492 544** (481 KiB) | 含 `born_frame: u32`、`offscreen_keep_left: u16` |
| `XformSegPool` | 2048 | 196 | **401 664** (392.3 KiB) | 每段 16×12 B + 4 B 动态程序状态 |
| `EnemyPool` | 256 | 165 | **42 784** (41.8 KiB) | 含每敌 48 B 脚本共享槽（4×i32 + 8×Fx） |
| `ShotPool` | 1024 | — | **28 800** (28.1 KiB) | |
| `ItemPool` | 1024 | 22 | **22 656** (22.1 KiB) | |
| `LaserPool` | 256 | 80 | **21 024** (20.5 KiB) | |
| `FieldPool` | 16 | — | **328** | |
| `WorldBody` 合计 | — | — | **1 095 192** (1.04 MiB) | 含 `players`/`boss_ui`/`spells`/`globals`/帧内输出缓冲 |
| `TaskPool` + 其余 | 256 | — | **249 912** (244.1 KiB) | 含每任务 4×80 B `ShooterSlot` 与插值槽 |
| **`World` 总计** | — | — | **1 345 104** (1.28 MiB) | 16 帧快照环 ≈ **20.5 MiB**；2048 并行 env ≈ **2.57 GiB** |

- 弹池单个 4 B 数组 = `8192 × 4 B = 32 KiB`。
- **积分热集** `x, y, vx, vy` = `4 × 32 KiB = 128 KiB`（远小于单核 L2）。
- **碰撞热集** `x, y, radius` (3×32 KiB) + `flags`/`delay` (2×8 KiB) ≈ `112 KiB`。
- 敌人 `script_int`/`script_fx` 与弹 `born_frame` 属于冷字段，模拟热相位不读，但仍参与全槽校验、快照复制与存档。

## 2. 缓存特征与约束

- **流式 L2 驻留**：每个热相位只碰 4–5 条数组（112–128 KiB），在现代 CPU 上可驻留私有 L2；顺序访问配合硬件预取隐藏 L2→L1 延迟。
- **最低空位分配红利**：活跃实体聚集在低索引前缀；稀疏场景（例如 512–1024 弹）仅触碰每条数组前 2–4 KiB，可直接驻留 L1D。
- **32 KiB 同组映射暗礁**：弹池单个 4 B 字段恰好为 32 KiB（2 的幂），若单核 L1D 为 32 KiB 8-way，同一相位同时访问 >8 条 32 KiB 数组可能触发 L1 组冲突（当前热相位 ≤5 条，安全；若未来突破可加小偏移 padding 打破 2 的幂对齐）。
- **大规模并行工作集**：单 `World` 为 **1.28 MiB**；1024–4096 并行 env 总计 **1.3–5.1 GiB**，远超 L3 缓存。并行吞吐高度受限于内存带宽、NUMA 首次触页归属（first-touch）以及 `copy_into`（reset 拷贝 1.28 MiB）的写带宽。
