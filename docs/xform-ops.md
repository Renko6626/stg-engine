# 弹变换 op 速查表（D4）

> **这是什么**：前半供脚本作者查表层操作签名，后半供维护者查槽编码与运行规则。普通sub内建签名另见[ECL速查](ecl-lang/7-reference.md)。
> **权威来源**（冲突时以它们为准）：`crates/stg-core/src/xform.rs` 常量（编号即契约）·
> 表层名称与参数类型见编译器 `xform_map.rs`、`typeck/xforms.rs`；历史D4设计仅供追溯，不覆盖后续控制流和动态参数扩展。
> **铁律**：op 编号已冻结、随金向量进回放/联机契约——增删改编号 = 过评审 + bump engine_ver
> （CLAUDE.md 自检清单第 3 条）。

## 表层操作签名

以下写在 `xformdef` 内，不带普通弹任务setter的占位handle，也没有返回值。使用有单位的 `fx`／`angle`；旧全常量编码可接受裸raw值，不应作为新脚本的默认写法。类型依据当前编译器动态参数检查。

| 写法 | 参数语义与效果 |
|---|---|
| `set_speed(speed: fx)` | 设置速率，回填速度分量 |
| `add_speed(delta: fx)` | 增加速率，delta可负 |
| `step_speed(target: fx, timing: int)` | 缓动到目标速率 |
| `set_angle(angle: angle)` | 设置方向，回填速度分量 |
| `turn(delta: angle)` | 一次相对转向 |
| `aim_player(offset: angle)` | 从当前弹瞄最近可瞄自机再加offset；无可瞄目标时不改方向 |
| `step_angle(target: angle, timing: int)` | 沿最短弧缓动到目标方向 |
| `set_ang_vel(omega: angle)` | 设置每帧角增量，启用极坐标连续运动 |
| `step_ang_vel(target: angle, timing: int)` | 按有符号角速度缓动，不走最短弧 |
| `set_accel(accel: fx)` | 设置沿向加速度，启用极坐标连续运动 |
| `step_accel(target: fx, timing: int)` | 缓动沿向加速度 |
| `set_gravity(ax: fx, ay: fx)` | 设置每帧笛卡尔速度增量，启用笛卡尔连续运动 |
| `step_vx(target: fx, timing: int)` | 缓动水平速度，保留另一分量 |
| `step_vy(target: fx, timing: int)` | 缓动垂直速度，保留另一分量 |
| `step_ax(target: fx, timing: int)` | 缓动水平加速度，启用笛卡尔连续运动 |
| `step_ay(target: fx, timing: int)` | 缓动垂直加速度，启用笛卡尔连续运动 |
| `stop_fx()` | 关闭连续运动模式；不清速度，也不取消已启动STEP |
| `set_sprite(shape: int, color: int)` | shape为逻辑行基址，color为原色槽；只换外观，不刷新出生半径 |
| `set_shape(shape: int)` | 换逻辑行基址，保留颜色 |
| `set_color(color: int)` | 换颜色，保留逻辑弹型；部分设置仍可能落到无效色槽 |
| `set_life(frames: int)` | 重设剩余寿命；更新及回收相位见下文 |
| `offscreen_keep(frames: int)` | 重设屏外保活0–65535；0取消，N保护前N−1次更新，寿命／消弹照常 |
| `wait(frames: int)` | 暂停序列游标0–65535帧；0同帧继续，已有效果照常推进 |
| `wait_signal(channel: int)` | 等待信号通道0–7的当帧脉冲 |
| `bounce_arm(walls: int, count: int)` | 墙位左/右/上/下=1/2/4/8，武装反弹次数，最多3次 |
| `goto label;` | 同一xformdef内同帧跳转；不是函数调用 |
| `loop(label, count);` | 循环体总执行count遍，0无限；count为非负编译期int常量 |

`timing = frames + 65536 * EASE_*`；例如 `step_speed(0fx, 30 + 65536 * EASE_QUAD_OUT)`。STEP非阻塞、占两物理槽；想等完成，可接 `wait(30)`，或写 `@30 step_speed(...)`。`@N`始终表示该操作执行后的等待，不能另加在wait/goto/loop上。

普通参数支持绑定、`at_spawn(expr)`、`at_effect(expr)`三个求值时点；标签及loop次数仍是静态控制信息。详细时序、缓存限制和可运行例子见[第4篇](ecl-lang/4-bullets.md#带参变换与求值时点engine_ver28)。同名操作按上下文区分：普通弹任务用 `set_speed(0, 2fx)`，xform用 `set_speed(2fx)`；普通 `aim_player()` 是角度查询，xform的 `aim_player(offset)` 是写方向。

没有表层 `end()`；到序列末尾自然结束。`spawn_pattern`仍为预留，编译器拒绝使用。下面的op编号、raw值与scratch布局属于底层编码，作者不需要手工填写。

当前段池2048段，每弹一段、随弹回收。2026-11-07曾在本机会话试配4096，随后用户决定排除无敌外壳下不适合训练的th18_s6_w08并撤回扩容，当前仍为ENGINE_VER35。

## 单位与编码约定

- 每槽 12B：`{ wait: u16, op: u8, _pad: u8, args: [i32; 2] }`。`args` 是裸 i32，每个 op
  自定义语义（I1 之下 Fx 与 i32 同位宽，"整数槽 vs 浮点槽"的区分不存在）。
- **速度/加速度**：Fx raw（Q16.16）——`65536 = 1.0 px/帧`。常用值：`32768`=0.5、`131072`=2.0。
- **角度**：BAM，语义住 args 低 16 位（一圈 65536）。**坐标系 y 向下为正**：
  `0`=右(+x)、`16384`=下(+y)、`32768`=左、`49152`=上。负增量写负 i32 字面量（op 层 `as u16` 回绕）。
- **wait**：发射本 op 后**恰等 `wait` 帧**再执行下一槽；`wait=0` 同帧连发。
  ⚠️ **表层记号 `@N op(...)` 里的 `N` 是这条 op 自己的 wait**——读起来像"到第 N 帧才做这条"
  的时间标签，实际是**后置延迟**（先执行、再等）。详见
  [`docs/ecl-lang/4-bullets.md`](ecl-lang/4-bullets.md)「`@N` 是后置延迟，不是时间标签」节。
  ⚠️ **段的时钟从弹的创建当帧起跑，而 `sh_task` 派的任务出生当帧不跑**——拿 `set_life` 自毁
  配 `sh_task` 开火做分裂弹时两条腿天生错开 1 帧，静默失败（子弹一颗不出、无任何诊断信号）。
  详见同一篇的「`sh_task` 与 xformdef 天生错开 1 帧」节。
- 序列 ≤16 槽；不足部分自动补零 = 天然 `END`。

## 底层 op 表

| ID | 名 | args[0] | args[1] | 槽数 | 效果 | 状态 |
<!-- 族号制 v2：十位=族号（1x 速率 / 2x 角度 / 3x 状态 / 4x 连续 / 5x 控制 / 6x 派生 / 7x 笛卡尔族） -->
|---|---|---|---|---|---|---|
| 0 | `END` | — | — | 1 | 序列终止（零初始化段天然 END） | ✅ M0-11a |
| 10 | `SET_SPEED` | speed (Fx raw) | — | 1 | 置速率，回填 `vx/vy` | ✅ |
| 11 | `ADD_SPEED` | Δspeed (Fx raw) | — | 1 | 速率增量（可负） | ✅ |
| 12 | `STEP_SPEED` | target (Fx raw) | frames (低16) \| easing id (高8) | **2** | 限时缓动到目标速率 | ✅ M0-11b |
| 20 | `SET_ANGLE` | angle (BAM) | — | 1 | 置朝向，回填 | ✅ |
| 21 | `TURN` | Δangle (BAM，可负) | — | 1 | 相对转向 | ✅ |
| 22 | `AIM_PLAYER` | Δangle (BAM) | — | 1 | 瞄最近可瞄自机 + 偏移（可瞄 = 非 ABSENT 非 GAMEOVER；无可瞄自机 → 静默 no-op） | ✅ |
| 23 | `STEP_ANGLE` | target (BAM) | 同上 | **2** | 限时缓动到目标角（最短弧） | ✅ M0-11b |
| 30 | `SET_SPRITE` | sprite id | — | 1 | 换贴图（表层写 `set_sprite(弹型, 颜色)`，编译期折叠进 args[0]） | ✅ |
| 31 | `SET_LIFE` | 寿命帧 | — | 1 | 重设寿命（"到时自爆"惯用法） | ✅ |
| 32 | `SET_SHAPE` | 形状基址 | 色轴宽度 stride（编译器写入） | 1 | 只换形状、保住颜色位（部分设，表层 `set_shape(形)`） | ✅ |
| 33 | `SET_COLOR` | 色号 | 色轴宽度 stride（编译器写入） | 1 | 只换颜色、保住形状位（部分设，表层 `set_color(色)`） | ✅ |
| 40 | `SET_ANG_VEL` | ω (BAM/帧, i16 语义) | — | 1 | 开 `POLAR_FX`（清 CART）——旋转弹 | ✅ |
| 41 | `SET_ACCEL` | a (Fx raw/帧²) | — | 1 | 沿向加速，开 `POLAR_FX`（清 CART） | ✅ |
| 42 | `SET_GRAVITY` | ax (Fx raw/帧²) | ay (Fx raw/帧²) | 1 | 笛卡尔加速，开 `CART_FX`（清 POLAR）——重力/漂移 | ✅ |
| 43 | `STOP_FX` | — | — | 1 | 清两模式位（连续效果全停） | ✅ |
| 44 | `STEP_ANG_VEL` | target (BAM/帧，i16 语义) | frames (低16) \| easing id (高8) | **2** | 缓动角速度，按有符号标量插值 | ✅ ENGINE_VER29 |
| 45 | `STEP_ACCEL` | target (Fx raw/帧²) | 同上 | **2** | 缓动沿向加速度，写入时开 POLAR（清 CART） | ✅ ENGINE_VER29 |
| 50 | `LOOP` | target_slot（合法操作／结束边界） | count | 1 | 计数跳转，同帧继续；表层`loop(label,n)` | ✅ ENGINE_VER34更新 |
| 51 | `WAIT_SIGNAL` | ch (0–7) | — | 1 | 停驻等信号脉冲（边沿触发，"全场齐转向"） | ✅ M0-11b |
| 52 | `BOUNCE_ARM` | walls 掩码（低 4 位：左/右/上/下） | n (≤3) | 1 | 反弹待命（场界折返镜像） | ✅ M0-11b |
| 53 | `WAIT` | 等待帧数（0–65535） | — | 1 | 只暂停游标；表层`wait(n)` | ✅ ENGINE_VER34 |
| 54 | `GOTO` | target_slot（合法操作／结束边界） | — | 1 | 无条件跳转，同帧继续；表层`goto label;` | ✅ ENGINE_VER34 |
| 55 | `OFFSCREEN_KEEP` | 保活倒计时（0–65535） | — | 1 | 重设逐弹屏外保活，不阻塞游标；表层`offscreen_keep(n)` | ✅ ENGINE_VER35 |
| 60 | `SPAWN_PATTERN` | pattern_id | Δangle | 1 | 按图样描述符表发一批子弹 | 📋 预留（随图样表另立一刀） |
| 70 | `STEP_VX` | target (Fx raw/帧) | frames (低16) \| easing id (高8) | **2** | 缓动水平速度，保留 vy，回填 speed/angle，不切换运动模式 | ✅ ENGINE_VER29 |
| 71 | `STEP_VY` | target (Fx raw/帧) | 同上 | **2** | 缓动垂直速度，保留 vx，回填 speed/angle，不切换运动模式 | ✅ ENGINE_VER29 |
| 72 | `STEP_AX` | target (Fx raw/帧²) | 同上 | **2** | 缓动水平加速度，保留 ay；写入时开 CART（清 POLAR） | ✅ ENGINE_VER29 |
| 73 | `STEP_AY` | target (Fx raw/帧²) | 同上 | **2** | 缓动垂直加速度，保留 ax；写入时开 CART（清 POLAR） | ✅ ENGINE_VER29 |

槽数 = `1 + ARITY[op]`；双槽 op 的第二槽是引擎 scratch；仅手工构造底层槽时写0占位，表层编译器自动补齐。

曲线id使用当前 `Easing` 枚举（30条，0–29），ECL优先引用 `EASE_*` 名称。
STEP的第二参数仍是打包值：`frames + 65536 * EASE_QUART_OUT`。
反向／超调输出不钳制；终帧仍写精确目标，`EASE_HOLD` 到时也会落到目标。
完整曲线及原作语义见[缓动对照表](easing-reference.md)。

所有 STEP 使用同一两槽布局与时序；`STEP_ANG_VEL` 写入时与 `SET_ANG_VEL` 一样开启 POLAR、清 CART。
每帧先按物理槽升序推进活跃 STEP，再执行当帧序列指令，随后进行运动积分。
冲突属性的混用不受支持；不检测、不取消、不接管，后续写入直接覆盖当时的值。
`STOP_FX` 只清运动模式，不取消 STEP；仍活跃的加速度／角速度 STEP 在后续写入时会重新开启对应模式。

## 关键语义（踩过坑的都在这）

- **LOOP计数**：count=0无限，count=N表示循环体总执行N次；耗尽后停在1，再进入同一指令不重置计数。计数存每颗弹自己的操作槽，无嵌套循环栈。
- **GOTO/LOOP同帧继续**：ENGINE_VER34起跳转不附加一帧等待。每弹每帧4096条序列操作为上限，耗尽后终止序列并计一次contract_viol；不删除子弹。
- **跳转与持续效果**：回跳不再缩小活跃STEP和已武装反弹的可见范围。STEP按已启动scratch推进，重新执行同一STEP时从当前值重启；反弹只读取实际执行过的ARM，跳过的槽不生效。
- **WAIT**：只停游标，已有STEP及持续运动继续；0帧同帧续跑。帧数范围0–65535，非法值沿用bad-args诊断，不通过截断改变等待时间。已有槽wait字段仍表示操作后等待，表层不允许新控制指令另加@N。
- **OFFSCREEN_KEEP**：只跳过屏外回收，寿命结束和消弹仍生效。执行后在当帧积分阶段递减，归零当帧恢复回收（N=1不保护本帧，N=200保护前199次更新）；0取消，重入重设。计时不依赖序列是否结束，delay及场景冻结时暂停。支持普通`@N`后置等待和三阶段参数求值；帧数越界沿用bad-args处理。
- **模式位与游标正交**：连续效果（4x 族）是持久开关，游标只负责在排程点开/关/改参。
  "之字 + 加速" = 循环里 TURN + 开局一次 SET_ACCEL——单游标天然并发。
  40/41 互相兼容（同属 POLAR），与 42 互斥（置一清另一）。
- **delay 期**（出现延迟）变换不走、不移动、不判定。
- **失败语义**：创建时 >16 槽或含未知 op → `create_bullet_with_xform` **整体失败**返回
  NULL（宁缺勿哑，弹和段都不产生）；段池满同。运行期撞未知 op / GOTO或LOOP目标非法 →
  `contract_viol` 计数 + 该弹序列就地终止（弹本体照常飞）。
- **序列终止 ≠ 弹死**：END 之后弹继续按当前状态飞；段随弹死（cleanup）才归还。
- **信号边沿 + 脉冲窗口**：`WAIT_SIGNAL` 只放行"当帧新脉冲"（边沿，非电平）——`signals[ch] ==
  frame+1` 才算数，脉冲过的帧一过就过，新停驻的弹听不到旧脉冲。`pulse_signal` 只在相位 4
  （`PH_XFORM`/`run_transforms`，即 `WAIT_SIGNAL` 消费本身）为止调用有效——debug 帧内断言钉死
  这条窗口；再晚脉冲当帧蒸发，正路是上层读事件、次帧经导演/ECL 转发。
- **反弹 walls 位图与耗尽语义**：`BOUNCE_ARM` 的 walls 掩码从弹自有段读（升序首个 `BOUNCE_ARM`
  槽的 `args[0]` 低 4 位：bit0=左/bit1=右/bit2=上/bit3=下），剩余次数住 `flags` 位 3-4（≤3）；
  每帧每轴至多反弹一次，位移后同帧折返（`x' = 2·墙−x`）；未武装的墙或次数耗尽 = 直接穿出，
  交由越界回收（cleanup）兜底，不会卡墙。
- **STEP 发射帧不 tick + 精确终值**：所有 STEP 发射当帧只初始化 scratch（起点值
  + active 位），不推进插值，从下一帧起才 tick；终帧（`elapsed == frames`）写精确目标值，不吃
  插值舍入；`LOOP` 重访 STEP 视同重新发射，自动从当前值重新武装 scratch。
- **部分设（`SET_SHAPE`/`SET_COLOR`）的 stride 为什么住 `args[1]`**：两个 op 要把 `sprite`
  拆回 `(形, 色)` 只改一维，旧静态槽ABI由编译器把绑定表的 `color_stride`
  一并写进槽的 `args[1]`，引擎侧按此值拆分逻辑外观；动态路径也会接收WorldTables校验参数，见文末。坏 stride
  （`<=0`，只有手工构造的镜像才会出现，编译器自己不产出）按 P4-b 计 `contract_viol` 后
  no-op，算术上用 `wrapping_add` 防近 `i32::MAX` 溢出 panic。

## 底层槽示例

**无限之字加速弹**（槽 0/1 只执行一次，LOOP 只圈 2..4）：

```text
[0] SET_SPEED  wait=0   args[65536, 0]     // 1.0 px/帧
[1] SET_ACCEL  wait=0   args[1638, 0]      // 0.025 px/帧²，持久生效
[2] TURN       wait=20  args[16384, 0]     // +90°
[3] TURN       wait=20  args[-16384, 0]    // -90°
[4] LOOP       wait=0   args[2, 0]         // 跳回槽 2，无限
```

**定时自爆弹**：

```text
[0] SET_SPEED  wait=45  args[131072, 0]    // 2.0 px/帧，等 45 帧
[1] SET_LIFE   wait=0   args[1, 0]         // 寿命置 1 → 同帧倒数归零 → 当帧回收
```

**信号齐转**（全场停驻弹群听一声令下同帧转向，两槽最小形）：

```text
[0] WAIT_SIGNAL wait=0  args[0, 0]         // 停驻等 0 号信号通道
[1] TURN        wait=0  args[16384, 0]     // 边沿命中：同帧转 +90°
```

导演/ECL 侧只需在合适帧调一次 `world.pulse_signal(0)`——所有停在槽 0 的弹当帧一起放行转向，
新创建、尚未排到这个 `WAIT_SIGNAL` 的弹不受这条已过去的脉冲影响。

## 消费入口

- **世界侧（现在）**：`WorldBody::create_bullet_with_xform(init, &[XformSlot]) -> BulletHandle`。
- **批量（M0-14）**：`WorldBody::create_bullets_batch(init, &[XformSlot], n_angle, angle0,
  angle_step, n_speed, speed0, speed_step) -> u16`——N×K 网格发射器（环/列/多重环）；xform
  非空时**每颗自有段拷贝，一次吃 N×K 个段**（段池2048：60-way 三重环带变换 = 180 段），
  段满按尽力而为降级计 `pool_full[XFORM]`。
- **ECL 侧（M1）**：丙方案 locals 区间引用——每槽 3 字，`word0 = (wait << 16) | (op << 8)`、
  `word1/2 = args`；16 槽 = 48 字 ≤ Task.locals[64]。
- **shooter（`sh_xform` + `sh_fire`，2026-07-31）**：`sh_xform(id, off, cnt)` 把丙方案区间
  **存进发射器槽**，`sh_fire(id)` 才消费——每颗弹自有段拷贝，**一次 `sh_fire` 吃
  `n_angle × n_speed` 个段**（`sh_xform` + `sh_count(0, 28, 5)` = 140 段），与上面 `batch`
  那条**是同一笔账**；段满同样尽力而为 + 短路，计 `pool_full[XFORM]`。
  区别只在**颗数不写在同一行**：`sh_count` 与 `sh_fire` 分处两句，循环里的 `sh_fire(0)`
  看不出它吃多少段。作者视角见 [`ecl-lang.md`](ecl-lang.md)"发射器"节坑④。


## 运行时表达式与段尾数据（ENGINE_VER28）

带参或动态声明使用共享只读程序。未标记动态参数在绑定时求值，`at_spawn`在出生时求值，`at_effect`每次进入操作时求值。具体值仍写入原args并执行现有操作。操作输入已知时校验动态通道、easing及外观；绑定失败保留旧发射器，出生失败不建弹，效果失败记contract_viol与BAD_ARGS并终止序列，弹保持最后有效运动状态。

每段仍为16×12 B，新增独立4 B程序/进入状态。出生后需保留C个i32旧值时，段尾使用ceil(C/2)个数据槽：`M + ceil(C/2) <= 16`，M含操作与STEP scratch。数据槽头为END，首个数据槽兼作终止位置；GOTO/LOOP目标不得进入scratch或捕获数据内部；自然END边界可作为出口。运行参数、LOOP计数和BOUNCE墙掩码不被借作捕获存储。

`set_sprite(shape,color)`保留两个语义轴，允许分别在出生和效果时采样，组合前分别校验并拒绝图集空格。`set_shape/set_color`只查对应轴，继续允许部分设置落到空格；args[1]仍存表派生stride。动态路径向相位4传入中立WorldTables以验证外观，保留旧静态槽ABI。

完整例子见[带参变换与求值时点](ecl-lang/4-bullets.md)。

ENGINE_VER30扩展：表达式允许`rand(n)`，绑定/出生/效果三个阶段共用World RNG；正界限每次调用消耗一次，n<=0不消耗。
效果只在操作进入时抽样，STEP运行与WAIT_SIGNAL等待期间保持，LOOP重入重新抽样；随机调用不做常量折叠或合并，短路跳过的分支不抽样。
已执行的取样不因后续参数检查失败回滚，操作的no-op+计数规则不变；未增加World字段、捕获槽或独立随机流。
