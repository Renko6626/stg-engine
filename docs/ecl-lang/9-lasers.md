# 9 · 激光

> 这一篇讲直线激光：`laser()` 建一条，`lz_*` 族操作它。激光是**一等实体**——射线原点 +
> 方向 + 射线上 `[start, end]` 一段，与弹走同一套池/句柄纪律。读之前先读
> [4 · 弹](4-bullets.md) 的发射器节：激光的"配一遍、改一句"思路和它很像，只是没有发射器槽。

**这一篇的三种形态**（也是转写原作时最常遇到的三种）：

| 形态 | 参数怎么填 | 例子 |
|---|---|---|
| 预警线 → 生效扫射 | `warn > 0`、`speed = 0`，出生后 `lz_omega` | 竖一条线警告 30 帧，然后慢慢扫 |
| 自机狙 | `warn > 0`，出生即 `aim_player() + a`（或出生后 `lz_aim`） | 线摆到自机方向再射 |
| 飞出去的棒子 | `warn = 0`、`active` 很大，出生后 `lz_speed` | 192px 的短棒沿射线匀速飞出 |

## 建一条激光

```
laser(color, x, y, angle, len, width, warn, active, fade) -> int
```

- `color ∈ 0..=15`：激光只有一种截面贴图，颜色就是全部外观。越界在运行时 `Fault`
  （`FAULT_BAD_OP`，同 `fire` 给坏外观的口径），**不建半成品**。
- `(x, y)` 是射线**原点**、`angle` 是方向（BAM）、`len` 是从原点到远端 `end` 的长度。
- `width` 是**判定宽度，也是画面宽度**（画多宽判多宽）；判定半高 = `width / 2`。
  负值/超界的几何量世界层会钳位并计一次违约，不必自己防。
- `warn / active / fade` 是三段时长（帧）：`warn` 帧预警（不判定）→ `active` 帧生效（判定）
  → `fade` 帧收缩（不判定）→ 回收。`warn = 0` 出生即生效；`fade = 0` 生效期一结束直接回收。
- 返回值是**打包激光句柄**：不透明值，别猜数值、别做算术；两个句柄相等 ⇔ 同一条激光。
  池满返回 `-1`（记 `pool_full[POOL_LASER]`，不 Fault）。

出生时的固定字段：`start = 0`、`end = start_len = len`、`speed = 0`、`omega = 0`——就是
"一条从原点长 `len` 的静止线"。要别的形态用下面的 `lz_*` 改。

## 形态一：预警线 → 扫射（`lz_omega`）

```ecl
// 竖一条 500px 的预警线，30 帧后生效 120 帧，再收缩 16 帧；
// 生效期以每帧 60 BAM（≈0.33°/帧）慢扫。
async sub sweep_laser() {
    var lz: int = laser(4, $self_x, $self_y, 90deg, 500.0fx, 32.0fx, 30, 120, 16);
    wait(30);                     // 先等预警走完
    lz_omega(lz, 60bam);          // 生效后每帧转多少 BAM；允许负（反向扫）
    wait(200);
    loop { wait(1); }
}

sub main() {
    _ = spawn_enemy(0.0fx, 96.0fx, 300, 1, 1000, 1, sweep_laser);
    loop { wait(1); }
}
```

`lz_omega` 的 `a` 是**每帧**增量（`angle` 类型，BAM），允许负（反向扫）——负角速度按 BAM
原始值的低 16 位**按位回绕**，不是钳到最大正转速。omega 在**预警、生效、收缩三态都生效**
（相位 5 每帧无条件把 `a` 加到 `angle` 上）；不想让预警线跟着转，就照上例出生后先
`wait(warn)` 再调用。原作"每 N 帧转一次 `a`"的写法
应保留为 `lz_rotate(lz, a); wait(N);` 的离散排程。`lz_omega` 每帧连续旋转，不能一般性替代，见文末。

## 形态二：自机狙（`aim_player() + a`）

`aim_player()` 在调用那一刻返回**从 owner 位置指向最近可瞄自机**的 `angle`（细则见
[4 · 弹](4-bullets.md) 的"自机狙"节）。发射瞬间就瞄，直接把它填进 `laser()` 的角度位、
再加偏移角：`laser(color, x, y, aim_player() + a, ...)`。出生后再改角度则用
`lz_aim(lz, off)`——它把激光角度设为**从激光原点到自机 0 的方向 + `off`**。两者基点
不同（`aim_player` 从 owner 自身，`lz_aim` 从激光原点），原点 ≠ owner 时不等价。

```ecl
// 预警 24 帧；出生即把线摆到自机方向 + 10°，生效 90 帧期间不再改角度，就是一条自机狙。
async sub aimed_laser() {
    var lz: int = laser(6, $self_x, $self_y, aim_player() + 10deg, 400.0fx, 24.0fx, 24, 90, 12);
    wait(150);
    loop { wait(1); }
}

sub main() {
    _ = spawn_enemy(0.0fx, 96.0fx, 300, 1, 1000, 1, aimed_laser);
    loop { wait(1); }
}
```

另一种写法是出生后再瞄：把角度位先填 `0deg`，紧接着调 `lz_aim(lz, 10deg)`。

## 形态三：飞出去的棒子（`lz_speed`）

`lz_speed(lz, speed, start_len)` 设速率与棒长：每帧 `end += speed`，同时
`start = max(start, end - start_len, 0)`——**近端跟着走**，所以看到的是一条定长棒子沿射线
飞出去，而不是无限长的线。`start` 越过 640 就出屏回收，不必自己 `lz_cancel`。

```ecl
// warn = 0：出生帧就生效；active 给足，等 start 越过 640 自动回收。
// 每帧长 4px、棒长 192px 的短棒沿 90° 方向飞出。
async sub spear() {
    var lz: int = laser(2, $self_x, $self_y, 90deg, 0.0fx, 6.0fx, 0, 9999, 0);
    lz_speed(lz, 4.0fx, 192.0fx);
    wait(240);
    loop { wait(1); }
}

sub main() {
    _ = spawn_enemy(0.0fx, 96.0fx, 300, 1, 1000, 1, spear);
    loop { wait(1); }
}
```

顺带：`lz_start(lz, s)` 把近端留空 `s`（原作第 4 关的 `start = 64`），`start > end` 时把
`end` 抬到 `start`——想"从敌人身前一点开始射"就用它。

## 挂靠：跟着敌人走（`lz_anchor`）

`lz_anchor(lz, enemy, ox, oy)` 把激光挂到敌号 `enemy` 上：此后每帧原点 =
`敌位置 + (ox, oy)`，转场/走位时不用自己重发。传 `-1` 解除挂靠（原点留在原地）。
**代际不符（槽被新敌复用）或敌人已死会自动脱钩**，原点留在最后跟到的位置，不跳到新敌身上。

```ecl
// 挂在自己（生成这条激光的敌）身上，偏移 (0, 8)：像一个跟着走的小炮塔。
async sub turret() {
    var lz: int = laser(3, $self_x, $self_y, 90deg, 300.0fx, 16.0fx, 0, 180, 16);
    lz_anchor(lz, $self_enemy, 0.0fx, 8.0fx);   // $self_enemy 是 owner 敌的打包敌号
    wait(60);
    lz_rotate(lz, 45deg);                       // 挂在原地一次性转 45°
    wait(60);
    lz_cancel(lz);                              // 提前收掉
    wait(30);
    loop { wait(1); }
}

sub main() {
    _ = spawn_enemy(0.0fx, 96.0fx, 300, 1, 1000, 1, turret);
    loop { wait(1); }
}
```

`lz_origin(lz, x, y)` 反过来直接设原点，并**解除挂靠**。`lz_alive(lz)` 探活（返 1/0，
只读不计数）——想复用句柄前先问一声，别对已经回收的槽瞎写。

## 读几何：`lz_x` / `lz_y` / `lz_angle` / `lz_near` / `lz_far`

五个只读口，读调用那一刻激光的原点、角度（BAM）、近端偏移 `start`、远端偏移 `end`（都是沿射线离原点的距离）。
只读、不计数；失效句柄返回 `0`——**0 不是哨兵**（原点在 0、角度朝右都合法），要先 `lz_alive(lz) == 1` 再读。
读的是**当前值**：相位 2 里读到的是上一帧推进完的结果，加上本帧此前写口做的修改；挂靠或 `lz_omega` 的激光，
脚本自己不知道它此刻转到哪、原点在哪，就靠这几个口。沿激光上某点的坐标 = 原点 + `d × (cos a, sin a)`，`d ∈ [near, far]`。

```ecl
// 光剑：挂在自己身上慢慢转；每 5 帧沿剑身每 48 px 放一颗慢弹（原作 Extra「沿激光铺弹」）。
// 激光挂靠 + omega 时脚本不知道几何，直接用读口读当前值。
async sub sword() {
    var lz: int = laser(2, $self_x, $self_y, 90deg, 420.0fx, 12.0fx, 30, 300, 16);
    lz_start(lz, 32.0fx);
    lz_anchor(lz, $self_enemy, 0.0fx, 0.0fx);
    lz_omega(lz, 60bam);
    wait(30);
    for k in 0..60 {
        wait(5);
        if lz_alive(lz) == 1 {
            var a: angle = lz_angle(lz);
            var d: fx = lz_near(lz);
            while d < lz_far(lz) {
                _ = fire(48, 2, lz_x(lz) + d * cos(a), lz_y(lz) + d * sin(a), 0.5fx, a + 90deg, none, none);
                d = d + 48.0fx;
            }
        }
    }
    loop { wait(1); }
}

sub main() {
    _ = spawn_enemy(0.0fx, 96.0fx, 300, 1, 1000, 1, sword);
    loop { wait(1); }
}
```

## 验证：`run --at F` 的激光表

`cargo run -p stg-harness -- run my.ecl --frames 300 --at 60` 在活弹表之后多打一张「活激光」表：
原点 `ox/oy`、角度（BAM 原值 + 度数）、`start/end`、`width`（判定宽度）、`speed`、`omega`、
`state`（0 预警 / 1 生效 / 2 收缩）、`timer`（本态已推进的步数）、三段时长和颜色。「峰值」「末帧」两行末尾也带激光条数，
峰值帧就是第一条激光出生的那一步。核「预警几帧、第几帧扫到哪个角度」就看这张表。

## 坏句柄与降级

激光句柄带代际，槽被复用后旧句柄可辨。拿已回收/代际不符的句柄调任何 `lz_*`：

- `lz_alive` 返 `0`（只读，不计数）；
- 其余写口一律 **no-op + `contract_viol` +1**，不 Fault、不改到复用槽里的新激光。

`lz_anchor` 还有一个专门的降级：`enemy` 不是 `-1` 但已失效（死了 / 槽被复用 / 越界）时
不挂靠、计一次违约——**不会**顺手把你原来挂着的锚也解掉。

## 取消与回收

`lz_cancel(lz)` 将尚未收缩的激光切到无判定的收缩态，并把该态timer置0；重复取消已经收缩的激光不重置timer。`fade>0` 时继续按收缩计时推进，未触发其他回收条件则在计时到期时回收，取消当帧不保证 `lz_alive` 变0。

`fade=0` 时，ECL在相位2取消的激光在当帧相位5回收；清弹field在相位7取消则等到下一次相位5。以上以对应相位正常推进为前提。取消生效与句柄回收是两个时间点。

## 原作转写的适用边界

本章定义目标引擎行为。原作编号、显示宽度与判定几何的关系，应查任务提供的作品规则书；不同作品或不同激光类型不能共用一个宽度缩放结论。

- **宽度**：目标width为完整判定宽，半高为width/2。TH06/NC常见半高w/4的分支可填w/2；TH18须按Line/Infinite及宽度区间分别换算，不能统一减半。
- **编号与句柄**：目标返回独立句柄；原作同编号可能对应多条激光。取消时保留实际关联集合，不能默认一个编号只存一个句柄，也不能默认全场取消与源过滤一致。
- **离散与连续转向**：`lz_rotate(lz,a); wait(N);` 保留间歇跳转；`lz_omega(lz,(a as int / N) as angle)` 在中间帧也改变方向，并有整数除法取整，两者一般不等价。只有明确接受连续化时才替换。
- **跟随原点**：源每帧位置确实等于同一敌位置加固定偏移时，才适合 `lz_anchor`；其他偏移或基点公式用 `lz_origin` 表达。
- **瞄准**：`aim_player()` 从owner选择最近可瞄自机，`lz_aim` 从激光原点指向自机0；按原作基点、目标和取样时点选择。
- **生命周期**：源每帧重建、扩宽／收缩、清除过滤等行为按具体作品恢复。目标三态不自动等价于原作各阶段，新的近似须按任务约定确认。

---

**上一篇** ← [8 · 报错、静默降级与已知限制](8-errors.md) ·
**索引** → [`.ecl` 手册](../ecl-lang.md)
