//! 相位 4 · 变换游标执行器（D4）。只排程：瞬时 op 调 D3 索引核，连续效果开模式位；
//! wait 语义 = 散文修正版（wait=W ⇒ 下一 op 恰在 W 帧后；见 spec 2026-07-16）。

use super::WorldBody;
use crate::math::{Angle, Fx};
use crate::xform::*;

pub(crate) enum FireResult {
    Continue,
    Terminate,
    /// 游标已跳到target，同帧继续，不设后置等待。
    Jumped,
}

/// STEP scratch 活跃位（扩展槽 args[1] bit31；低 16 位 = elapsed）。
pub(crate) const STEP_ACTIVE: i32 = 1 << 31;
const SEQUENCE_BUDGET: u32 = 4096;

impl WorldBody {
    pub(crate) fn run_transforms(
        &mut self,
        programs: &program::XformPrograms,
        tables: &crate::tables::WorldTables,
    ) {
        self.phase_enter(super::PH_XFORM);
        // C 组：xform 游标（`xform_wait`/`xform_next`）随场景一起冻结——它是弹幕演化的
        // 一部分，跑了就等于时停期间弹还在"变形"。
        if self.scene_frozen() {
            return;
        }
        let nw = self.bullets.alive.len();
        for w in 0..nw {
            let bits = self.bullets.alive[w];
            if bits == 0 {
                continue;
            }
            let base = w * 64;
            // 快速跳过全哑弹块：XFORM_NONE = 0xFFFF，按位与恒等于 0xFFFF 当且仅当 64 槽全无变换。
            let mut all_none = XFORM_NONE;
            for &h in &self.bullets.transform_head[base..base + 64] {
                all_none &= h;
            }
            if all_none == XFORM_NONE {
                continue;
            }
            self.run_transforms_word(base, bits, programs, tables);
        }
    }

    #[inline(never)]
    fn run_transforms_word(
        &mut self,
        base: usize,
        mut bits: u64,
        programs: &program::XformPrograms,
        tables: &crate::tables::WorldTables,
    ) {
        if bits == u64::MAX {
            let heads = &self.bullets.transform_head[base..base + 64];
            let delays = &self.bullets.delay[base..base + 64];
            let flags = &self.bullets.flags[base..base + 64];
            let waits = &self.bullets.xform_wait[base..base + 64];
            let nexts = &self.bullets.xform_next[base..base + 64];
            let mut any_work = false;
            for k in 0..64 {
                let active = (heads[k] != XFORM_NONE)
                    & (delays[k] == 0)
                    & (((flags[k] & crate::bullets::BULLET_STEP_LIVE) != 0)
                        | (waits[k] != 0)
                        | (nexts[k] < SLOTS_PER_SEG as u8));
                any_work |= active;
            }
            if !any_work {
                return;
            }
        }
        while bits != 0 {
            let i = base + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if self.bullets.transform_head[i] == XFORM_NONE {
                continue; // 哑弹
            }
            if self.bullets.delay[i] > 0 {
                continue; // 激活前变换不走（delay 递减归 integrate）
            }
            if self.bullets.flags[i] & crate::bullets::BULLET_STEP_LIVE != 0 {
                self.tick_steps(i); // 与游标并发：wait/WAIT_SIGNAL 期间插值照走
            }
            if self.bullets.xform_wait[i] > 0 {
                self.bullets.xform_wait[i] -= 1;
                if self.bullets.xform_wait[i] > 0 {
                    continue;
                }
                // 递减归零：当帧放行（wait=W ⇒ 恰 W 帧后发射）
            }
            if (self.bullets.xform_next[i] as usize) < SLOTS_PER_SEG {
                self.advance_cursor(i, programs, tables);
            }
        }
    }

    /// 游标推进：从 xform_next 起连发直到wait门/终止/本弹序列预算耗尽。
    fn advance_cursor(
        &mut self,
        i: usize,
        programs: &program::XformPrograms,
        tables: &crate::tables::WorldTables,
    ) {
        if self.bullets.xform_next[i] as usize >= SLOTS_PER_SEG {
            return; // 已终止（哨兵 16）——短路，含伪造段号已终止后的重复调用
        }
        let seg = self.bullets.transform_head[i];
        if seg as usize >= SEG_CAP {
            // P4-b：非哨兵越界段号（只能来自绕过写 API 的伪造）→ 计数 + 序列终止，不 panic
            self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
            self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
            return;
        }
        let mut remaining = SEQUENCE_BUDGET;
        loop {
            let next = self.bullets.xform_next[i] as usize;
            if next >= SLOTS_PER_SEG {
                return; // 已终止（哨兵 16）
            }
            if remaining == 0 {
                self.xform_bad_args();
                self.xforms.program_states[seg as usize].sampled_slot_plus_one = 0;
                self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
                return;
            }
            remaining -= 1;
            let mut slot = match self.resolve_xform_slot(i, programs, tables) {
                Ok(slot) => slot,
                Err(_) => {
                    self.xform_bad_args();
                    self.xforms.program_states[seg as usize].sampled_slot_plus_one = 0;
                    self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
                    return;
                }
            };
            if slot.op == OP_END {
                self.xforms.program_states[seg as usize].sampled_slot_plus_one = 0;
                self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
                return;
            }
            if matches!(slot.op, OP_LOOP | OP_GOTO)
                && !self.xform_jump_target_valid(i, slot.args[0], programs)
            {
                self.xform_bad_args();
                self.xforms.program_states[seg as usize].sampled_slot_plus_one = 0;
                self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
                return;
            }
            if slot.op == OP_WAIT {
                if !(0..=u16::MAX as i32).contains(&slot.args[0]) {
                    self.xform_bad_args();
                    self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
                    return;
                }
                slot.wait = slot.args[0] as u16;
            }
            if slot.op == OP_WAIT_SIGNAL {
                let ch = slot.args[0];
                if !(0..crate::world::SIGNAL_CHANNELS as i32).contains(&ch) {
                    self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
                    self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
                    return;
                }
                if self.signals[ch as usize] != self.frame.wrapping_add(1) {
                    return; // 停驻：不步进、不设 wait，次帧再看
                }
                // 边沿命中：视同已发射，落到下方公共步进（本 op 的 wait 生效）
            } else {
                match self.fire_op(i, slot) {
                    FireResult::Terminate => {
                        self.xforms.program_states[seg as usize].sampled_slot_plus_one = 0;
                        self.bullets.xform_next[i] = SLOTS_PER_SEG as u8;
                        return;
                    }
                    FireResult::Jumped => {
                        self.xforms.program_states[seg as usize].sampled_slot_plus_one = 0;
                        continue;
                    }
                    FireResult::Continue => {}
                }
            }
            self.xforms.program_states[seg as usize].sampled_slot_plus_one = 0;
            self.bullets.xform_wait[i] = slot.wait;
            self.bullets.xform_next[i] = (next + 1 + ARITY[slot.op as usize] as usize) as u8;
            if slot.wait > 0 {
                return; // wait 门（设置帧不递减）
            }
        }
    }

    /// 发射一个 op。瞬时/连续 = D3 索引核薄封装；未知 op = P4-b 终止。
    fn fire_op(&mut self, i: usize, slot: XformSlot) -> FireResult {
        match slot.op {
            OP_SET_SPEED => self.set_speed_at(i, Fx::from_raw(slot.args[0])),
            OP_ADD_SPEED => {
                self.materialize_polar(i); // 读 speed 之前先补齐陈值
                let v = self.bullets.speed[i] + Fx::from_raw(slot.args[0]);
                self.set_speed_at(i, v);
            }
            OP_SET_ANGLE => self.set_angle_at(i, Angle(slot.args[0] as u16)),
            OP_TURN => self.turn_at(i, Angle(slot.args[0] as u16)),
            OP_AIM_PLAYER => self.aim_at_player_at(i, Angle(slot.args[0] as u16)),
            OP_SET_SPRITE => self.bullets.sprite[i] = slot.args[0] as u16,
            // 部分设：把 sprite 拆回 (形, 色) 再只改一维。stride 从槽里来（编译器写入），
            // 故世界层不需要表、也不认识"颜色"这回事（spec §4.4）。
            //
            // `args[0]` 用 `wrapping_add`（不是裸 `+`）：与 codegen 侧 `OpFold2` 折叠处的
            // `wrapping_add` 同源理由——`args[0]` 来自伪造/旧版/M4 对端镜像时可以是任意
            // i32，前门敞开（`xform_args_valid`——create 期护栏——只查 op 是否已实现 /
            // STEP 扩展槽 / easing id / LOOP target，不查 op 32/33 的 args 取值；本刀让
            // 32/33 进了 `op_implemented`，任何非本编译器产出的镜像都能把这条路走通）。
            // P4-b 要求坏参数确定性降级不 panic；裸 `+` 在 dev profile
            // （workspace `Cargo.toml` 开着 `overflow-checks=true`）下会因溢出 panic。
            OP_SET_SHAPE => {
                let stride = slot.args[1];
                if stride <= 0 {
                    // P4-b：手工构造的坏槽（编译器不会产出）——确定性 no-op + 计数，不除零
                    self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
                } else {
                    let cur = self.bullets.sprite[i] as i32;
                    self.bullets.sprite[i] = slot.args[0].wrapping_add(cur % stride) as u16;
                }
            }
            OP_SET_COLOR => {
                let stride = slot.args[1];
                if stride <= 0 {
                    self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
                } else {
                    let cur = self.bullets.sprite[i] as i32;
                    self.bullets.sprite[i] = (cur - cur % stride).wrapping_add(slot.args[0]) as u16;
                }
            }
            OP_SET_LIFE => self.bullets.life[i] = slot.args[0] as u16,
            OP_OFFSCREEN_KEEP => {
                if (0..=u16::MAX as i32).contains(&slot.args[0]) {
                    self.bullets.offscreen_keep_left[i] = slot.args[0] as u16;
                } else {
                    self.xform_bad_args();
                }
            }
            OP_SET_ANG_VEL => self.set_ang_vel_at(i, slot.args[0] as i16),
            OP_SET_ACCEL => self.set_accel_at(i, Fx::from_raw(slot.args[0])),
            OP_SET_GRAVITY => {
                self.set_gravity_at(i, Fx::from_raw(slot.args[0]), Fx::from_raw(slot.args[1]))
            }
            OP_STOP_FX => self.stop_fx_at(i),
            op if is_step(op) => {
                let frames = (slot.args[1] & 0xFFFF) as u32;
                if frames == 0 {
                    // 合法退化：瞬时 SET
                    self.write_step_value(i, slot.op, slot.args[0]);
                    // A dynamic STEP may reenter with duration zero while its old scratch is active.
                    let idx = self.bullets.xform_next[i] as usize;
                    if idx + 1 < SLOTS_PER_SEG {
                        let seg = self.bullets.transform_head[i];
                        self.xforms.seg_slots_mut(seg)[idx + 1].args[1] = 0;
                    }
                } else {
                    // scratch 无条件重初始化（LOOP 重访 = 自动重新武装）
                    let idx = self.bullets.xform_next[i] as usize;
                    if idx + 1 >= SLOTS_PER_SEG {
                        // P4-b：末槽 STEP 无扩展槽空间（create 期空间校验属后续任务；此为发射期兜底）
                        self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
                        return FireResult::Terminate;
                    }
                    let seg = self.bullets.transform_head[i];
                    let start = self.read_step_value(i, slot.op);
                    let ext = &mut self.xforms.seg_slots_mut(seg)[idx + 1];
                    ext.args[0] = start;
                    ext.args[1] = STEP_ACTIVE; // elapsed = 0
                    self.bullets.flags[i] |= crate::bullets::BULLET_STEP_LIVE;
                }
            }
            OP_WAIT => {}
            OP_GOTO => {
                self.bullets.xform_next[i] = slot.args[0] as u8;
                return FireResult::Jumped;
            }
            OP_LOOP => return self.fire_loop(i, slot),
            OP_BOUNCE_ARM => {
                let n = slot.args[1];
                if !(0..=3).contains(&n) {
                    self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
                }
                let n = n.clamp(0, 3) as u8;
                let seg = self.bullets.transform_head[i] as usize;
                let fired = self.bullets.xform_next[i] + 1;
                let previous = self.xforms.program_states[seg].reserved;
                if previous == 0 || fired < previous {
                    self.xforms.program_states[seg].reserved = fired;
                }
                self.bullets.flags[i] = (self.bullets.flags[i]
                    & !crate::bullets::BULLET_BOUNCE_MASK)
                    | (n << crate::bullets::BULLET_BOUNCE_SHIFT);
            }
            _ => {
                // 未实现 op（11b 预留编号 / 族内空隙 / 一切垃圾值）：P4-b——计数 + 序列终止（两机同样跳过）
                self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
                return FireResult::Terminate;
            }
        }
        FireResult::Continue
    }

    fn xform_jump_target_valid(
        &self,
        i: usize,
        target: i32,
        programs: &program::XformPrograms,
    ) -> bool {
        let seg = self.bullets.transform_head[i];
        let state = self.xforms.program_states[seg as usize];
        if state.program_plus_one != 0 {
            return programs
                .get_plus_one(state.program_plus_one)
                .is_some_and(|p| p.is_boundary(target));
        }
        if target == SLOTS_PER_SEG as i32 {
            return true;
        }
        if !(0..SLOTS_PER_SEG as i32).contains(&target) {
            return false;
        }
        let mut k = 0;
        let slots = self.xforms.seg_slots(seg);
        while k < SLOTS_PER_SEG {
            if k == target as usize {
                return true;
            }
            k += 1 + ARITY[slots[k].op as usize] as usize;
        }
        false
    }

    /// LOOP（spec 三细则）：count 0=无限跳；1=耗尽不跳（永停 1，走正常步进）；N=写回 N-1 跳。
    /// 跳转不设wait、同帧继续；target须为已校验操作边界或自然结束哨兵。
    fn fire_loop(&mut self, i: usize, slot: XformSlot) -> FireResult {
        let target = slot.args[0];
        if !(0..=SLOTS_PER_SEG as i32).contains(&target) {
            self.diag.contract_viol = self.diag.contract_viol.wrapping_add(1);
            return FireResult::Terminate;
        }
        let next = self.bullets.xform_next[i] as usize;
        let seg = self.bullets.transform_head[i];
        let count = self.xforms.seg_slots(seg)[next].args[1];
        if count < 0 {
            self.xform_bad_args();
            return FireResult::Terminate;
        }
        match count {
            0 => { /* 无限 */ }
            1 => return FireResult::Continue, // 耗尽：不跳，落空走正常步进（wait 生效）
            n => self.xforms.seg_slots_mut(seg)[next].args[1] = n - 1,
        }
        self.bullets.xform_next[i] = target as u8;
        FireResult::Jumped
    }

    /// 推进本弹全部活跃 STEP 插值（升序，I4）。与游标并发：序列终止后插值照走完。
    /// 只在 `BULLET_STEP_LIVE` 置位时被调用（`run_transforms` 见 0 就跳过）；扫完一遍若发现
    /// 没有任何活跃 STEP 了，清掉该位，下一帧起本弹不再进这个函数。
    fn tick_steps(&mut self, i: usize) {
        let seg = self.bullets.transform_head[i];
        if seg as usize >= SEG_CAP {
            // P4-b：伪造越界段号——advance_cursor 负责计数+终止，这里只需不 panic。
            self.bullets.flags[i] &= !crate::bullets::BULLET_STEP_LIVE;
            return;
        }
        let mut live = false;
        let mut s = 0usize;
        while s < SLOTS_PER_SEG {
            let main = self.xforms.seg_slots(seg)[s];
            if is_step(main.op) && s + 1 < SLOTS_PER_SEG {
                let ext = self.xforms.seg_slots(seg)[s + 1];
                if ext.args[1] & STEP_ACTIVE != 0 {
                    self.tick_one_step(i, seg, s, main, ext);
                    live |= self.xforms.seg_slots(seg)[s + 1].args[1] & STEP_ACTIVE != 0;
                }
            }
            s += 1 + ARITY[main.op as usize] as usize;
        }
        if !live {
            self.bullets.flags[i] &= !crate::bullets::BULLET_STEP_LIVE;
        }
    }

    /// 单个活跃 STEP 的一帧推进。绝对插值（每帧从 start 重算，不累积误差）。
    fn tick_one_step(&mut self, i: usize, seg: u16, s: usize, main: XformSlot, ext: XformSlot) {
        let frames = (main.args[1] & 0xFFFF) as i64; // 发射时已保证 > 0
        let elapsed = ((ext.args[1] & 0xFFFF) as i64 + 1).min(frames);
        let done = elapsed == frames;
        let t = crate::math::Fx::from_raw(((elapsed << 16) / frames) as i32);
        let e =
            crate::math::easing::ease(crate::math::easing::from_id((main.args[1] >> 16) as u8), t);
        if main.op != OP_STEP_ANGLE {
            let start = ext.args[0];
            let target = if main.op == OP_STEP_ANG_VEL {
                main.args[0] as i16 as i32
            } else {
                main.args[0]
            };
            let v = if done {
                target // 终帧写精确终值（不吃插值舍入）
            } else {
                // 负 i64 >> 为算术右移（向负无穷取整）——确定性，两平台一致
                let d = ((target as i64 - start as i64) * e.raw() as i64) >> 16;
                (start as i64 + d) as i32
            };
            self.write_step_value(i, main.op, v);
        } else {
            let start = Angle(ext.args[0] as u16);
            let delta = (main.args[0] as u16).wrapping_sub(start.raw()) as i16; // 最短弧带方向
            let scaled = if done {
                delta
            } else {
                // 算术右移，同上
                ((delta as i64 * e.raw() as i64) >> 16) as i16
            };
            self.set_angle_at(i, start.add_delta(scaled));
        }
        let ext_mut = &mut self.xforms.seg_slots_mut(seg)[s + 1];
        ext_mut.args[1] = if done {
            elapsed as i32 // 清 active
        } else {
            STEP_ACTIVE | elapsed as i32
        };
    }

    fn read_step_value(&mut self, i: usize, op: u8) -> i32 {
        match op {
            OP_STEP_SPEED | OP_STEP_ANGLE => {
                self.materialize_polar(i);
                if op == OP_STEP_SPEED {
                    self.bullets.speed[i].raw()
                } else {
                    self.bullets.angle[i].raw() as i32
                }
            }
            OP_STEP_ANG_VEL => self.bullets.ang_vel[i] as i32,
            OP_STEP_ACCEL => self.bullets.accel[i].raw(),
            OP_STEP_VX => self.bullets.vx[i].raw(),
            OP_STEP_VY => self.bullets.vy[i].raw(),
            OP_STEP_AX => self.bullets.ax[i].raw(),
            OP_STEP_AY => self.bullets.ay[i].raw(),
            _ => unreachable!("STEP 分类与读取不一致"),
        }
    }

    /// 每条 STEP 按槽序直接写入；不取消其它 STEP，也不协调冲突属性。
    fn write_step_value(&mut self, i: usize, op: u8, value: i32) {
        let fx = Fx::from_raw(value);
        match op {
            OP_STEP_SPEED => self.set_speed_at(i, fx),
            OP_STEP_ANGLE => self.set_angle_at(i, Angle(value as u16)),
            OP_STEP_ANG_VEL => self.set_ang_vel_at(i, value as i16),
            OP_STEP_ACCEL => self.set_accel_at(i, fx),
            OP_STEP_VX | OP_STEP_VY => {
                if op == OP_STEP_VX {
                    self.bullets.vx[i] = fx;
                } else {
                    self.bullets.vy[i] = fx;
                }
                self.backfill_polar(i);
            }
            OP_STEP_AX => self.set_gravity_at(i, fx, self.bullets.ay[i]),
            OP_STEP_AY => self.set_gravity_at(i, self.bullets.ax[i], fx),
            _ => unreachable!("STEP 分类与写入不一致"),
        }
    }

    /// 武装墙掩码：读取实际已执行的最低槽BOUNCE_ARM，不受游标跳转影响。
    /// 只对 flags 位 3-4 非零的弹调用（调用方保证）；武装弹必然有段。
    pub(crate) fn bounce_walls_of(&self, i: usize) -> u8 {
        let seg = self.bullets.transform_head[i];
        if seg as usize >= SEG_CAP {
            return 0; // 伪造段号护栏同款：无段即无墙
        }
        let fired = self.xforms.program_states[seg as usize].reserved;
        if fired != 0 && fired as usize <= SLOTS_PER_SEG {
            let slot = self.xforms.seg_slots(seg)[fired as usize - 1];
            if slot.op == OP_BOUNCE_ARM {
                return (slot.args[0] & 0xF) as u8;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use crate::input::InputFrame;
    use crate::math::{Angle, Fx};
    use crate::xform::*;

    fn slot(wait: u16, op: u8, a0: i32, a1: i32) -> XformSlot {
        XformSlot {
            wait,
            op,
            _pad: 0,
            args: [a0, a1],
        }
    }

    /// 造一颗静止带段弹（远离自机），返回池索引（单弹场景恒 0）。
    fn xf_bullet(w: &mut crate::step::World, seq: &[XformSlot]) -> usize {
        let h = w.body.create_bullet_with_xform(
            crate::bullets::BulletInit {
                x: Fx::from_int(0),
                y: Fx::from_int(100),
                vx: Fx::ZERO,
                vy: Fx::ZERO,
                speed: Fx::ZERO,
                angle: Angle::ZERO,
                ang_vel: 0,
                accel: Fx::ZERO,
                ax: Fx::ZERO,
                ay: Fx::ZERO,
                sprite: 0,
                radius: Fx::from_int(2),
                delay: 0,
                life: 0xFFFF,
                flags: 0,
                grazed_by: 0,
                transform_head: 0,
                xform_wait: 0,
                xform_next: 0,
                offscreen_keep_left: 0,
                born_frame: 0,
            },
            seq,
        );
        w.body.bullets.get(h).unwrap()
    }

    #[test]
    fn offscreen_keep_expires_after_n_updates_and_allows_return() {
        for frames in [0, 1, 200] {
            let mut w = crate::step::World::new(1);
            let i = xf_bullet(&mut w, &[slot(0, OP_OFFSCREEN_KEEP, frames, 0)]);
            w.body.bullets.x[i] = Fx::from_int(1000);
            for f in 0..frames.max(1) as u32 {
                crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
                assert_eq!(w.body.bullets.is_alive(i), f + 1 < frames as u32);
            }
        }
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(2, OP_OFFSCREEN_KEEP, 3, 0),
                slot(0, OP_SET_SPRITE, 1, 0),
            ],
        );
        w.body.bullets.x[i] = Fx::from_int(1000);
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        w.body.bullets.x[i] = Fx::ZERO;
        for f in 1..4 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
        }
        assert!(w.body.bullets.is_alive(i));
        assert_eq!(w.body.bullets.offscreen_keep_left[i], 0);
        assert_eq!(w.body.bullets.sprite[i], 1);
    }

    #[test]
    fn offscreen_keep_resets_cancels_and_does_not_mask_other_deaths() {
        for (life, cleared) in [(1, false), (0xFFFF, true)] {
            let mut w = crate::step::World::new(1);
            let i = xf_bullet(&mut w, &[slot(0, OP_OFFSCREEN_KEEP, 200, 0)]);
            w.body.bullets.x[i] = Fx::from_int(1000);
            w.body.bullets.life[i] = life;
            if cleared {
                w.body.bullets.flags[i] |= crate::bullets::BULLET_CLEARED;
            }
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
            assert!(!w.body.bullets.is_alive(i));
            assert!(w.vanished().is_empty());
        }
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_OFFSCREEN_KEEP, 200, 0),
                slot(1, OP_OFFSCREEN_KEEP, 3, 0),
                slot(0, OP_OFFSCREEN_KEEP, 0, 0),
            ],
        );
        w.body.bullets.x[i] = Fx::from_int(1000);
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.offscreen_keep_left[i], 2);
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1));
        assert!(!w.body.bullets.is_alive(i));

        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(0, OP_OFFSCREEN_KEEP, 200, 0)]);
        w.body.bullets.x[i] = Fx::from_int(1000);
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        w.body.freeze_left = [10, 0];
        w.body.bullets.flags[i] |= crate::bullets::BULLET_CLEARED;
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1));
        assert!(!w.body.bullets.is_alive(i));
        assert!(w.vanished().is_empty());
    }

    #[test]
    fn offscreen_keep_bad_frames_are_rejected_or_runtime_noop() {
        for frames in [-1, 65536] {
            let mut w = crate::step::World::new(1);
            let seq = [
                slot(0, OP_OFFSCREEN_KEEP, 3, 0),
                slot(0, OP_SET_SPRITE, 1, 0),
            ];
            let i = xf_bullet(&mut w, &seq);
            let seg = w.body.bullets.transform_head[i];
            w.body.xforms.seg_slots_mut(seg)[0].args[0] = frames;
            w.body.bullets.offscreen_keep_left[i] = 8;
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
            assert_eq!(w.body.bullets.offscreen_keep_left[i], 7);
            assert_eq!(w.body.bullets.sprite[i], 1);
            assert_eq!(w.body.diag.contract_viol, 1);
        }
    }

    #[test]
    fn offscreen_keep_pauses_for_delay_and_scene_freeze() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(0, OP_OFFSCREEN_KEEP, 200, 0)]);
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        w.body.bullets.delay[i] = 1;
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1));
        assert_eq!(w.body.bullets.offscreen_keep_left[i], 199);
        w.body.freeze_left = [10, 0];
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(2));
        assert_eq!(w.body.bullets.offscreen_keep_left[i], 199);
        w.body.freeze_left = [0, 0];
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(3));
        assert_eq!(w.body.bullets.offscreen_keep_left[i], 198);
    }

    /// wait 语义判别式（散文修正版）：wait=W ⇒ 下一 op 恰在 W 帧后发射。
    /// 帧 0 发 SET_SPEED（当帧生成当帧参与，相位 4 在相位 5 前）→ 帧 2 发 TURN（wait=2）。
    #[test]
    fn wait_semantics_fires_exactly_w_frames_later() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(2, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_TURN, 16384, 0), // +90°
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0)); // 帧0：SET_SPEED 发射
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(1));
        assert_eq!(w.body.bullets.angle[i], Angle::ZERO, "帧0 TURN 不得发射");
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1)); // 帧1：wait 中
        assert_eq!(w.body.bullets.angle[i], Angle::ZERO, "帧1 TURN 不得发射");
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(2)); // 帧2：TURN 发射
        assert_eq!(
            w.body.bullets.angle[i],
            Angle::QUARTER,
            "wait=2 应恰在 2 帧后发射"
        );
    }

    /// wait=0 同帧连发：三个 op 一帧全发。
    #[test]
    fn wait_zero_chains_same_frame() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SPEED, Fx::from_int(2).raw(), 0),
                slot(0, OP_TURN, 8192, 0),
                slot(0, OP_SET_SPRITE, 9, 0),
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(2));
        assert_eq!(w.body.bullets.angle[i], Angle(8192));
        assert_eq!(w.body.bullets.sprite[i], 9);
    }

    /// END 终止：其后的槽永不发射；终止后弹照常存活飞行。
    #[test]
    fn end_terminates_sequence() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_END, 0, 0),
                slot(0, OP_SET_SPEED, Fx::from_int(9).raw(), 0), // 死代码
            ],
        );
        for f in 0..5u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
        }
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(1), "END 后不得再发射");
        assert!(w.body.bullets.is_alive(i), "终止 ≠ 弹死");
    }

    /// 伪造越界段号（绕过写 API 直接改 `transform_head`，非 XFORM_NONE 哨兵）：P4-b——
    /// contract_viol + 序列终止，不 panic；终止哨兵短路使第二次 step 不重复计数。
    #[test]
    fn forged_out_of_range_segment_terminates_without_panic() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(0, OP_SET_SPRITE, 1, 0)]);
        w.body.bullets.transform_head[i] = 3000;
        let cv0 = w.body.diag.contract_viol;
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.diag.contract_viol, cv0 + 1, "伪造越界段号恰计一次");
        assert_eq!(w.body.bullets.xform_next[i], 16, "序列终止（哨兵）");
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1));
        assert_eq!(
            w.body.diag.contract_viol,
            cv0 + 1,
            "终止哨兵短路——第二次 step 不重复计数"
        );
    }

    /// 未知 op（运行期段被涂改出垃圾值）：P4-b——contract_viol + 序列终止，弹活着。
    #[test]
    fn unknown_op_terminates_and_counts() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(1, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_TURN, 100, 0),
            ],
        );
        let seg = w.body.bullets.transform_head[i];
        w.body.xforms.seg_slots_mut(seg)[1].op = 99; // 涂改成未知（族外垃圾值）
        let cv0 = w.body.diag.contract_viol;
        for f in 0..4u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
        }
        assert_eq!(w.body.diag.contract_viol, cv0 + 1, "未知 op 恰计一次");
        assert_eq!(w.body.bullets.angle[i], Angle::ZERO, "未知 op 后序列终止");
    }

    /// delay 门：delay 期变换不走（D3 已挡移动，这里挡游标）。
    #[test]
    fn delay_gate_blocks_transforms() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(0, OP_SET_SPEED, Fx::from_int(3).raw(), 0)]);
        w.body.bullets.delay[i] = 2;
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1));
        assert_eq!(w.body.bullets.speed[i], Fx::ZERO, "delay 期不发射");
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(2));
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(3), "delay 尽后发射");
    }

    /// 连续开关 op：一帧内开 POLAR（SET_ANG_VEL）→ 开 CART（SET_GRAVITY 清 POLAR）→ STOP 清两位。
    #[test]
    fn continuous_ops_toggle_mode_bits() {
        use crate::bullets::{BULLET_CART_FX, BULLET_POLAR_FX};
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_ANG_VEL, 512, 0),
                slot(0, OP_SET_GRAVITY, 0, 16384),
                slot(0, OP_STOP_FX, 0, 0),
                slot(0, OP_SET_ACCEL, 3277, 0),
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        let fl = w.body.bullets.flags[i];
        assert_ne!(fl & BULLET_POLAR_FX, 0, "终态 SET_ACCEL 开 POLAR");
        assert_eq!(fl & BULLET_CART_FX, 0);
        assert_eq!(w.body.bullets.ang_vel[i], 512);
        assert_eq!(w.body.bullets.ay[i].raw(), 16384);
        assert_eq!(w.body.bullets.accel[i].raw(), 3277);
    }

    /// LOOP 地板判别式：count=2 ⇒ 循环体恰执行 2 次（TURN 两次 = 半圈），耗尽停 1、不再跳。
    #[test]
    fn loop_count_two_executes_body_exactly_twice() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_TURN, 16384, 0),   // 槽0：+90°，同帧执行
                slot(0, OP_LOOP, 0, 2),       // 槽1：跳回槽0，count=2
                slot(0, OP_SET_SPRITE, 5, 0), // 槽2：耗尽落空后发射
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.angle[i], Angle::HALF, "同帧TURN恰两次");
        assert_eq!(w.body.bullets.sprite[i], 5, "耗尽后落空到槽2");
        let seg = w.body.bullets.transform_head[i];
        assert_eq!(w.body.xforms.seg_slots(seg)[1].args[1], 1, "耗尽态永停 1");
    }

    /// 回跳只改变游标；已激活STEP和实际执行的ARM继续，跳过的低槽ARM不得生效。
    #[test]
    fn jump_preserves_active_steps_and_armed_walls() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_GOTO, 4, 0),
                slot(0, OP_BOUNCE_ARM, 1, 3), // 被跳过的低槽不能遮盖真正执行的ARM
                slot(0, OP_WAIT, 2, 0),
                slot(0, OP_GOTO, 2, 0),
                slot(0, OP_STEP_SPEED, Fx::from_int(4).raw(), 4),
                slot(0, OP_END, 0, 0),
                slot(0, OP_BOUNCE_ARM, 2, 3),
                slot(0, OP_GOTO, 2, 0),
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.xform_next[i], 3);
        assert_eq!(w.body.bounce_walls_of(i), 2);
        for f in 1..=4u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
            assert_eq!(w.body.bullets.speed[i], Fx::from_int(f as i32));
            assert_eq!(w.body.bounce_walls_of(i), 2);
        }
        assert_eq!(w.body.diag.contract_viol, 0);
    }

    /// LOOP count=0 无限：跑 60 帧角度持续推进、序列不终止。
    #[test]
    fn loop_count_zero_is_infinite() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(1, OP_TURN, 1024, 0), slot(0, OP_LOOP, 0, 0)]);
        for f in 0..60u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
        }
        assert!(w.body.bullets.xform_next[i] < 16, "无限循环不终止");
        assert_ne!(w.body.bullets.angle[i], Angle::ZERO, "持续转向");
    }

    /// 无等待死循环在本弹4096op预算后终止一次，保留子弹。
    #[test]
    fn zero_wait_loop_budget_terminates_sequence_once() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(0, OP_TURN, 1024, 0), slot(0, OP_LOOP, 0, 0)]);
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.diag.contract_viol, 1);
        assert_eq!(w.body.bullets.xform_next[i], 16);
        assert!(w.body.bullets.is_alive(i));
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1));
        assert_eq!(w.body.diag.contract_viol, 1);
        assert!(w.body.bullets.is_alive(i));
    }

    #[test]
    fn wait_zero_and_goto_continue_same_frame_with_per_bullet_loop_counts() {
        let mut w = crate::step::World::new(1);
        let mut seq = [
            slot(0, OP_WAIT, 0, 0),
            slot(0, OP_GOTO, 3, 0),
            slot(0, OP_SET_SPEED, Fx::from_int(99).raw(), 0),
            slot(0, OP_ADD_SPEED, Fx::from_int(1).raw(), 0),
            slot(0, OP_LOOP, 3, 3),
            slot(0, OP_GOTO, 16, 0),
        ];
        let a = xf_bullet(&mut w, &seq);
        seq[4].args[1] = 2;
        let b = xf_bullet(&mut w, &seq);
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.speed[a], Fx::from_int(3));
        assert_eq!(w.body.bullets.speed[b], Fx::from_int(2));
        assert_eq!(w.body.bullets.xform_next[a], 16);
        assert_eq!(w.body.bullets.xform_next[b], 16);
        assert_eq!(w.body.diag.contract_viol, 0);
    }

    /// LOOP target 越界：P4-b——contract_viol + 序列终止。
    /// create 期已挡 target 越界（A1-3 还债，见 `create_bullet_with_xform` 的边界位图校验）——
    /// 这里改走"运行期段被涂改"绕过前门（create 期 target=0 合法：自环，同款自环已由
    /// `zero_wait_loop_budget_terminates_sequence_once` 钉住预算行为），钉住 fire 侧兜底仍在。
    #[test]
    fn loop_bad_target_terminates() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(0, OP_LOOP, 0, 0)]); // create 期合法：target=0 自环
        let seg = w.body.bullets.transform_head[i];
        w.body.xforms.seg_slots_mut(seg)[0].args[0] = 17; // 16为自然结束，17才越界
        let cv0 = w.body.diag.contract_viol;
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.diag.contract_viol, cv0 + 1);
        assert_eq!(w.body.bullets.xform_next[i], 16, "序列终止");
    }

    /// 瞬时 op 全家判别：ADD_SPEED 累加、SET_ANGLE 置角、AIM 指向自机、SET_LIFE 重设寿命。
    #[test]
    fn instant_ops_discriminating_sweep() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_ADD_SPEED, Fx::from_int(2).raw(), 0), // → 3
                slot(0, OP_SET_ANGLE, 4096, 0),
                slot(0, OP_AIM_PLAYER, 0, 0), // 弹(0,100)→自机(0,384)：正下
                slot(0, OP_SET_LIFE, 7, 0),
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(3));
        let aim = crate::math::cordic::atan2(Fx::from_int(284), Fx::ZERO);
        assert_eq!(
            w.body.bullets.angle[i], aim,
            "AIM 覆盖 SET_ANGLE 且指向自机"
        );
        assert_eq!(
            w.body.bullets.life[i],
            7 - 1,
            "SET_LIFE=7 且本帧 integrate 已倒数 1"
        );
    }

    /// 边沿语义三连：停驻不动 → 当帧脉冲放行（同帧转向）→ 次帧不重复放行。
    #[test]
    fn wait_signal_edge_release() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_WAIT_SIGNAL, 3, 0),
                slot(0, OP_TURN, 16384, 0),
            ],
        );
        // 帧 0-1：无脉冲，停驻
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1));
        assert_eq!(w.body.bullets.angle[i], Angle::ZERO, "无脉冲不得放行");
        // 帧 2：导演槽脉冲（step_with_director 在相位 2 调闭包）→ 相位 4 同帧放行
        crate::step::step_with_director(
            &mut w,
            &crate::tables::TABLES_V0,
            &crate::ecl::image::EclImage::empty(),
            &InputFrame::empty(2),
            |b| b.pulse_signal(3),
        );
        assert_eq!(w.body.bullets.angle[i], Angle::QUARTER, "当帧脉冲当帧放行");
        // 帧 3：无新脉冲——已放行的弹不受影响，且新停驻弹听不到旧脉冲
        let j = xf_bullet(
            &mut w,
            &[slot(0, OP_WAIT_SIGNAL, 3, 0), slot(0, OP_SET_SPRITE, 9, 0)],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(3));
        assert_eq!(
            w.body.bullets.sprite[j], 0,
            "旧脉冲是边沿不是电平：次帧不得放行"
        );
    }

    /// 坏通道号：create 期放行（op 合法），运行期 P4-b——计数 + 序列终止。
    #[test]
    fn wait_signal_bad_channel_terminates() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(&mut w, &[slot(0, OP_WAIT_SIGNAL, 8, 0)]);
        let cv0 = w.body.diag.contract_viol;
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.diag.contract_viol, cv0 + 1);
        assert_eq!(w.body.bullets.xform_next[i], 16, "坏通道终止序列");
    }

    /// pulse_signal 本体契约：写 frame+1；坏通道 no-op + 计数。
    #[test]
    fn pulse_signal_contract() {
        let mut w = crate::step::World::new(1);
        w.body.pulse_signal(2);
        assert_eq!(w.body.signals[2], w.body.frame.wrapping_add(1));
        let cv0 = w.body.diag.contract_viol;
        w.body.pulse_signal(8); // 越界
        assert_eq!(w.body.diag.contract_viol, cv0 + 1);
        assert_eq!(w.body.last_status, crate::world::STATUS_BAD_ARGS);
    }

    /// STEP_SPEED 判别式：Linear 缓动 4 帧从 1.0 到 3.0——逐帧值与手算参考逐位相等，
    /// 第 4 帧后恰为精确终值且 active 清零。
    #[test]
    fn step_speed_linear_hits_exact_waypoints() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_STEP_SPEED, Fx::from_int(3).raw(), 4), // frames=4, easing=Linear(0)
                slot(0, OP_SET_SPRITE, 0, 0), // scratch 扩展槽由步进跳过——这里是槽 3
            ],
        );
        // 帧 0：SET_SPEED 发射 + STEP 发射（scratch 初始化，elapsed=0，本帧不 tick）
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(1), "发射帧不 tick");
        // 帧 1..4：每帧 +0.5（linear：1 + t×2，t = k/4）
        for k in 1..=4u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(k));
            let expect = Fx::from_raw(65536 + (k as i32 * 2 * 65536) / 4);
            assert_eq!(w.body.bullets.speed[i], expect, "第 {k} tick");
        }
        // 完成：active 清零，速度停在精确终值
        let seg = w.body.bullets.transform_head[i];
        assert_eq!(
            w.body.xforms.seg_slots(seg)[2].args[1] & (1 << 31),
            0,
            "active 应清"
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(5));
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(3), "完成后值冻结");
    }

    #[test]
    fn scalar_steps_use_existing_curves_and_preserve_the_other_axis() {
        for (op, start, target, midpoint) in [
            (OP_STEP_VX, 65536, -65536, 32768),
            (OP_STEP_VY, 131072, -131072, 65536),
            (OP_STEP_AX, 65536, -65536, 32768),
            (OP_STEP_AY, 131072, -131072, 65536),
            (OP_STEP_ACCEL, 65536, -65536, 32768),
            // The unsigned BAM encoding must still interpolate signed angular velocity.
            (OP_STEP_ANG_VEL, 400, (-400i16 as u16) as i32, 200),
        ] {
            let mut w = crate::step::World::new(1);
            let i = xf_bullet(&mut w, &[slot(0, op, target, 2 | (1 << 16))]);
            w.body.bullets.vx[i] = Fx::from_int(1);
            w.body.bullets.vy[i] = Fx::from_int(2);
            w.body.backfill_polar(i);
            w.body.bullets.ax[i] = Fx::from_int(1);
            w.body.bullets.ay[i] = Fx::from_int(2);
            w.body.bullets.accel[i] = Fx::from_int(1);
            w.body.bullets.ang_vel[i] = 400;
            let end = if op == OP_STEP_ANG_VEL { -400 } else { target };
            for (frame, expected) in [start, midpoint, end, end].into_iter().enumerate() {
                crate::world::test_support::step_t(&mut w, &InputFrame::empty(frame as u32));
                let actual = match op {
                    OP_STEP_VX => w.body.bullets.vx[i].raw(),
                    OP_STEP_VY => w.body.bullets.vy[i].raw(),
                    OP_STEP_AX => w.body.bullets.ax[i].raw(),
                    OP_STEP_AY => w.body.bullets.ay[i].raw(),
                    OP_STEP_ACCEL => w.body.bullets.accel[i].raw(),
                    OP_STEP_ANG_VEL => w.body.bullets.ang_vel[i] as i32,
                    _ => unreachable!(),
                };
                assert_eq!(actual, expected, "op {op}, frame {frame}");
                match op {
                    OP_STEP_VX => assert_eq!(w.body.bullets.vy[i], Fx::from_int(2)),
                    OP_STEP_VY => assert_eq!(w.body.bullets.vx[i], Fx::from_int(1)),
                    OP_STEP_AX => assert_eq!(w.body.bullets.ay[i], Fx::from_int(2)),
                    OP_STEP_AY => assert_eq!(w.body.bullets.ax[i], Fx::from_int(1)),
                    _ => {}
                }
            }
            assert_eq!(w.body.diag.contract_viol, 0);
        }
    }

    #[test]
    fn scalar_steps_zero_frames_write_immediately() {
        for (op, target) in [
            (OP_STEP_VX, -65536),
            (OP_STEP_VY, -131072),
            (OP_STEP_AX, -32768),
            (OP_STEP_AY, 16384),
            (OP_STEP_ACCEL, -16384),
            (OP_STEP_ANG_VEL, -512),
        ] {
            let mut w = crate::step::World::new(1);
            let i = xf_bullet(&mut w, &[slot(0, op, target, 0)]);
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
            let actual = match op {
                OP_STEP_VX => w.body.bullets.vx[i].raw(),
                OP_STEP_VY => w.body.bullets.vy[i].raw(),
                OP_STEP_AX => w.body.bullets.ax[i].raw(),
                OP_STEP_AY => w.body.bullets.ay[i].raw(),
                OP_STEP_ACCEL => w.body.bullets.accel[i].raw(),
                OP_STEP_ANG_VEL => w.body.bullets.ang_vel[i] as i32,
                _ => unreachable!(),
            };
            assert_eq!(actual, target, "op {op}");
            if op == OP_STEP_VX {
                assert_eq!(w.body.bullets.speed[i], Fx::from_int(1));
                assert_eq!(w.body.bullets.angle[i], Angle::HALF);
            }
            assert_eq!(
                w.body.bullets.flags[i] & crate::bullets::BULLET_STEP_LIVE,
                0
            );
        }
    }

    #[test]
    fn extended_curves_work_through_bullet_step_creation_and_ticks() {
        for (curve, middle) in [(14, 0), (15, 8), (29, 14), (24, -6)] {
            let mut w = crate::step::World::new(1);
            let i = xf_bullet(
                &mut w,
                &[
                    slot(0, OP_STEP_SPEED, Fx::from_int(8).raw(), 4 | (curve << 16)),
                    slot(0, OP_END, 0, 0),
                ],
            );
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
            assert_eq!(w.body.bullets.speed[i], Fx::ZERO, "发射帧不推进");
            for f in 1..=2 {
                crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
            }
            assert_eq!(w.body.bullets.speed[i], Fx::from_int(middle));
            for f in 3..=4 {
                crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
            }
            assert_eq!(w.body.bullets.speed[i], Fx::from_int(8));
            assert_eq!(w.body.diag.contract_viol, 0);
        }

        for (curve, middle_angle) in [(29, 52500), (24, 43036)] {
            let mut w = crate::step::World::new(1);
            let i = xf_bullet(
                &mut w,
                &[
                    slot(0, OP_STEP_ANGLE, 30000, 4 | (curve << 16)),
                    slot(0, OP_END, 0, 0),
                ],
            );
            for f in 0..=2 {
                crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
            }
            assert_eq!(
                w.body.bullets.angle[i],
                Angle(middle_angle),
                "角度超调保留BAM回绕"
            );
            for f in 3..=4 {
                crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
            }
            assert_eq!(w.body.bullets.angle[i], Angle(30000));
        }
    }

    /// A1-(1) ARITY 步进判别：STEP 双槽——游标必须跳过扩展槽，直接发射其后的 op。
    /// 若步进错成 1，游标会把 scratch 当 op 读（垃圾/END）→ SET_SPRITE 永不发射。
    #[test]
    fn arity_stepping_skips_extension_slot() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_STEP_SPEED, Fx::from_int(2).raw(), 8),
                slot(0, OP_END, 0, 0), // 槽 1 = 扩展槽（发射时被 scratch 覆写）
                slot(0, OP_SET_SPRITE, 7, 0), // 槽 2：STEP 之后的下一个真 op
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.sprite[i], 7, "游标须按 1+ARITY 跳过扩展槽");
    }

    /// STEP_ANGLE 最短弧：从 350°(BAM 63715) 缓动到 10°(BAM 1820)——走 +20° 短弧而非 −340°。
    #[test]
    fn step_angle_shortest_arc_wraps() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_ANGLE, 63715, 0),
                slot(0, OP_STEP_ANGLE, 1820, 2), // 2 帧, Linear
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1)); // t=0.5：中点应在回绕缝上
        let mid = w.body.bullets.angle[i].raw();
        assert!(
            !(1820..=63715).contains(&mid),
            "中点须在短弧上（跨 0），实际 {mid}"
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(2));
        assert_eq!(w.body.bullets.angle[i], Angle(1820), "终值精确");
    }

    /// frames=0 合法退化：视同瞬时 SET，不激活 scratch、不计数。
    #[test]
    fn step_zero_frames_is_instant_set() {
        let mut w = crate::step::World::new(1);
        let cv0;
        let i = {
            let i = xf_bullet(&mut w, &[slot(0, OP_STEP_SPEED, Fx::from_int(5).raw(), 0)]);
            cv0 = w.body.diag.contract_viol;
            i
        };
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0));
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(5));
        assert_eq!(w.body.diag.contract_viol, cv0, "合法退化不计数");
        let seg = w.body.bullets.transform_head[i];
        assert_eq!(
            w.body.xforms.seg_slots(seg)[1].args[1] & (1 << 31),
            0,
            "不激活"
        );
    }

    /// LOOP 重访 STEP = 自动重新武装（scratch 重初始化纪律）：第二轮从新起点插值。
    #[test]
    fn loop_rearms_step_from_new_start() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(2, OP_STEP_SPEED, Fx::from_int(2).raw(), 2), // 槽0；wait 2 让插值先跑完
                slot(0, OP_END, 0, 0), // 槽1：扩展槽占位（发射时被 scratch 覆写）
                slot(0, OP_ADD_SPEED, Fx::from_int(3).raw(), 0), // 槽2：完成后猛加 3（起点被改变）
                slot(1, OP_LOOP, 0, 2), // 槽3：跳回槽0，共 2 轮
            ],
        );
        for f in 0..12u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
        }
        // 第一轮：0→2（2帧）→ +3 = 5；第二轮重武装：5→2（2帧）→ +3 = 5；终态 5
        assert_eq!(
            w.body.bullets.speed[i],
            Fx::from_int(5),
            "第二轮须从 5 重新插到 2 再 +3"
        );
    }

    /// P4-b 兜底：STEP 在第 15 槽（无扩展槽空间）——发射期计数 + 终止，不 panic。
    /// create 期的空间校验已落地（A1-2 还债，见 `create_bullet_with_xform`）——这条路径
    /// 经写 API 已到不了这里；本测试改走"运行期段被涂改"绕过前门，钉住 fire 侧兜底仍在
    /// （与 `unknown_op_terminates_and_counts`/`loop_bad_target_terminates` 同款套路）。
    #[test]
    fn step_at_last_slot_terminates_without_panic() {
        let mut w = crate::step::World::new(1);
        let seq = [slot(0, OP_SET_SPRITE, 0, 0); 16];
        let i = xf_bullet(&mut w, &seq); // create 期合法：16 槽全瞬时 op
        let seg = w.body.bullets.transform_head[i];
        // 运行期涂改末槽为 STEP——前门已挡不了这条路，只能靠段直写模拟。
        w.body.xforms.seg_slots_mut(seg)[15] = slot(0, OP_STEP_SPEED, Fx::from_int(2).raw(), 4);
        let cv0 = w.body.diag.contract_viol;
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0)); // 槽 0..15 全 wait=0 同帧连发
        assert_eq!(w.body.diag.contract_viol, cv0 + 1, "末槽 STEP 恰计一次");
        assert_eq!(w.body.bullets.xform_next[i], 16, "序列终止");
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1)); // 不再计数、不 panic
        assert_eq!(w.body.diag.contract_viol, cv0 + 1);
    }

    /// 招牌语义：`SET_COLOR` 保形、`SET_SHAPE` 保色。
    /// 判别力：若任一 op 退化成"整个 sprite = args[0]"（即 SET_SPRITE 的行为），
    /// 期望值 41/57 会变成 9/48，本测试立刻红。
    ///
    /// **直调 `run_transforms()`（相位 4）而非全量 `step_t`**：与 `integrate.rs`/
    /// `collide.rs`/`settle.rs` 里"设 phase_guard 后直调单相位函数"的先例同构——省去
    /// 无关相位（integrate 会因 speed=0 之外的原因扰动其它字段）的噪声。**slot 0 的 wait
    /// 故意设为 1（非 0）**：wait 语义是"发射本 op 后等 wait 帧再执行下一槽"，wait=0 会让
    /// 两个 op 在同一次 `run_transforms()` 调用内连锁触发（`wait_zero_chains_same_frame`
    /// 已钉死这个连锁行为）——本测试要拆成两次独立调用分别观测，必须让 slot 0 gate 住。
    #[test]
    fn set_color_preserves_shape_and_set_shape_preserves_color() {
        const STRIDE: i32 = 16;
        let mut w = crate::step::World::new(1);
        // 起点：第 2 形第 5 色 = 2*16+5 = 37
        let i = xf_bullet(
            &mut w,
            &[
                slot(1, OP_SET_COLOR, 9, STRIDE), // 只换色 → 2*16+9 = 41；wait=1 防同帧连锁
                slot(1, OP_SET_SHAPE, 3 * STRIDE, STRIDE), // 只换形 → 3*16+9 = 57
            ],
        );
        w.body.bullets.sprite[i] = (2 * STRIDE + 5) as u16;

        #[cfg(debug_assertions)]
        {
            w.body.phase_guard = crate::world::PH_XFORM;
        }
        w.body.run_transforms(
            &crate::xform::program::XformPrograms::empty(),
            &crate::tables::TABLES_V0,
        );
        assert_eq!(w.body.bullets.sprite[i], 41, "SET_COLOR 必须保住形状位");

        #[cfg(debug_assertions)]
        {
            w.body.phase_guard = crate::world::PH_XFORM;
        }
        w.body.run_transforms(
            &crate::xform::program::XformPrograms::empty(),
            &crate::tables::TABLES_V0,
        );
        assert_eq!(w.body.bullets.sprite[i], 57, "SET_SHAPE 必须保住颜色位");
    }

    /// P4-b：坏 stride（手工构造的槽，编译器不会产出）→ 计 contract_viol 且 sprite 不变，
    /// 不 panic、不除零。
    ///
    /// **判别力（复审 Minor 3 修法）**：坏 stride 必须是 **no-op**，不是"终止序列"——
    /// 若把 `OP_SET_SHAPE`/`OP_SET_COLOR` 两个解释臂整个删掉，op 会落进 `fire_op` 底部的
    /// 未知 op 兜底，那里同样"计 contract_viol + 不改 sprite"，本测试若只看这两点会照样
    /// 绿，抓不住"两个解释臂被删"这种回归。区别在于：未知 op 兜底会**终止序列**
    /// （`xform_next` 跳到哨兵 16），而本刀的坏 stride 分支只是那一槽 no-op、序列照常往下
    /// 走。挂一条真 op（`OP_SET_LIFE`）在坏 stride 槽后面，断言它照常执行，把这个可观测
    /// 差异钉死。
    #[test]
    fn partial_sprite_ops_reject_bad_stride() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_COLOR, 9, 0), // 坏 stride：no-op + 计数，不终止序列
                slot(0, OP_SET_LIFE, 1, 0),  // 判别力：终止序列的话这一条永不执行
            ],
        );
        w.body.bullets.sprite[i] = 37;
        let before = w.body.diag.contract_viol;

        #[cfg(debug_assertions)]
        {
            w.body.phase_guard = crate::world::PH_XFORM;
        }
        w.body.run_transforms(
            &crate::xform::program::XformPrograms::empty(),
            &crate::tables::TABLES_V0,
        );

        assert_eq!(w.body.bullets.sprite[i], 37, "坏 stride 必须 no-op");
        assert_eq!(
            w.body.diag.contract_viol,
            before + 1,
            "坏 stride 必须计一次契约违规"
        );
        assert_eq!(
            w.body.bullets.life[i], 1,
            "坏 stride 是 no-op 不是终止——序列必须继续执行后续 op\
             （未实现 op 的兜底会终止序列，若两臂被整个删掉这里会读到初始寿命而不是 1）"
        );
    }

    /// P4-b 破口判别式（复审必修二）：`args[0]` 接近 `i32::MAX` 的伪造槽（编译器不会产出
    /// ——前门在 `xform_args_valid`：create 期护栏只查 op 是否已实现 / STEP 扩展槽 /
    /// easing id / LOOP target，不查 op 32/33 的 args 取值；本刀让 32/33 进了
    /// `op_implemented`，任何非本编译器产出的镜像——手拼 / 旧版 / M4 对端——都能把这条路
    /// 走通）。裸 `+` 在 dev profile（workspace `Cargo.toml` 开着 `overflow-checks=true`）
    /// 下会因溢出 panic；`wrapping_add` 必须保证：不 panic + sprite 落在某个逐位确定的
    /// 截断值 + 序列照常继续（挂在后面的 `OP_SET_LIFE` 必须照常执行）。
    #[test]
    fn partial_sprite_ops_wrap_instead_of_panicking_on_near_max_args() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_COLOR, i32::MAX, 16),
                slot(0, OP_SET_LIFE, 1, 0), // 判别力：panic 或提前终止的话这一条读不到 1
            ],
        );
        w.body.bullets.sprite[i] = 37; // 2*16+5：cur - cur%stride = 32

        #[cfg(debug_assertions)]
        {
            w.body.phase_guard = crate::world::PH_XFORM;
        }
        w.body.run_transforms(
            &crate::xform::program::XformPrograms::empty(),
            &crate::tables::TABLES_V0,
        ); // 不 panic 即达标（这是本测试存在的第一理由）

        // 32i32.wrapping_add(i32::MAX) 的位模式是 0x8000_001F；`as u16` 截断到低 16 位
        // = 0x001F = 31——手算值，不是照抄实现表达式，真正独立验证"确定"而非"不崩就行"。
        assert_eq!(
            w.body.bullets.sprite[i], 31,
            "wrapping 后必须落在逐位确定的截断值，不是 panic 也不是未定义行为"
        );
        assert_eq!(
            w.body.bullets.life[i], 1,
            "坏参数确定性降级，不得终止序列——后续 op 必须照常执行"
        );
    }

    /// B27：`OP_SET_SHAPE` 的近 `i32::MAX` 对称腿——两臂的 `wrapping_add` 覆盖此前不对称
    /// （只有 `OP_SET_COLOR` 有腿，`OP_SET_SHAPE` 若被误改回裸 `+`，全套测试抓不到，要等
    /// 某个真实脚本凑巧撞上大数值才在别处炸出来）。
    ///
    /// **判别力**：手算截断值，不照抄实现表达式——`sprite=37`、`stride=16` ⇒ `cur % stride`
    /// = 5；`i32::MAX.wrapping_add(5)` 位模式 `0x8000_0004`，`as u16` 取低 16 位 = 4。
    /// 后随的 `OP_SET_LIFE` 押住"坏参数不得终止序列"。
    #[test]
    fn set_shape_wraps_instead_of_panicking_on_near_max_args() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SHAPE, i32::MAX, 16),
                slot(0, OP_SET_LIFE, 1, 0), // 判别力：panic 或提前终止的话这一条读不到 1
            ],
        );
        w.body.bullets.sprite[i] = 37; // 2*16+5：cur % stride = 5

        #[cfg(debug_assertions)]
        {
            w.body.phase_guard = crate::world::PH_XFORM;
        }
        w.body.run_transforms(
            &crate::xform::program::XformPrograms::empty(),
            &crate::tables::TABLES_V0,
        ); // 不 panic 即达标

        assert_eq!(
            w.body.bullets.sprite[i], 4,
            "wrapping 后必须落在逐位确定的截断值（0x8000_0004 的低 16 位）"
        );
        assert_eq!(
            w.body.bullets.life[i], 1,
            "坏参数确定性降级，不得终止序列——后续 op 必须照常执行"
        );
    }

    /// easing id 经 STEP 通路的判别：QuadIn(id=1) 2 帧从 1.0 到 3.0——
    /// t=0.5 时 QuadIn=0.25（烘焙表精确采样点），v = 1 + 2×0.25 = 1.5 逐位相等。
    #[test]
    fn step_speed_quadin_waypoint_exact() {
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_STEP_SPEED, Fx::from_int(3).raw(), 2 | (1 << 16)), // frames=2, QuadIn
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0)); // 发射帧不 tick
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1)); // t=0.5 → 0.25
        assert_eq!(
            w.body.bullets.speed[i].raw(),
            98304,
            "1 + 2×QuadIn(0.5) = 1.5"
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(2));
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(3), "终值精确");
    }

    /// §2 跳过位：STEP 武装即置位、插值走完那帧清零；期间弹照常推进。
    #[test]
    fn step_live_bit_set_on_arm_and_cleared_on_finish() {
        use crate::bullets::BULLET_STEP_LIVE;
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_SET_SPEED, Fx::from_int(1).raw(), 0),
                slot(0, OP_STEP_SPEED, Fx::from_int(3).raw(), 2), // frames=2
            ],
        );
        assert_eq!(
            w.body.bullets.flags[i] & BULLET_STEP_LIVE,
            0,
            "未发射前无位"
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0)); // 武装
        assert_ne!(w.body.bullets.flags[i] & BULLET_STEP_LIVE, 0, "武装帧置位");
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1)); // tick 1/2
        assert_ne!(w.body.bullets.flags[i] & BULLET_STEP_LIVE, 0, "进行中保持");
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(2)); // tick 2/2 = 完成
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(3));
        assert_eq!(
            w.body.bullets.flags[i] & BULLET_STEP_LIVE,
            0,
            "完成那帧清零"
        );
    }

    /// 两个 STEP 重叠：短的先完成时位必须保留，直到长的也完成（Review Focus 1）。
    /// 注：两个 STEP 各占用主槽+扩展槽（arity 1），故显式给出 4 槽（含各自的扩展槽占位），
    /// 不能像 brief 草稿那样只给 2 槽——那样第二个 STEP 会被当成第一个的扩展槽吃掉，
    /// 实际跑不出"两个独立重叠 STEP"（沿用 `loop_rearms_step_from_new_start` 的扩展槽占位写法）。
    #[test]
    fn step_live_bit_survives_until_last_overlapping_step_finishes() {
        use crate::bullets::BULLET_STEP_LIVE;
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_STEP_ANGLE, 16384, 4),                 // 槽0：主，4 帧
                slot(0, OP_END, 0, 0), // 槽1：扩展槽占位（发射时被 scratch 覆写）
                slot(0, OP_STEP_SPEED, Fx::from_int(2).raw(), 1), // 槽2：主，1 帧
                slot(0, OP_END, 0, 0), // 槽3：扩展槽占位
            ],
        );
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(0)); // 两个都武装
        crate::world::test_support::step_t(&mut w, &InputFrame::empty(1)); // SPEED 完成，ANGLE 1/4
        assert_eq!(w.body.bullets.speed[i], Fx::from_int(2));
        assert_ne!(
            w.body.bullets.flags[i] & BULLET_STEP_LIVE,
            0,
            "ANGLE 仍在进行"
        );
        for f in 2..=4u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
        }
        assert_eq!(w.body.bullets.angle[i], Angle(16384), "长 STEP 走完到终值");
        assert_eq!(w.body.bullets.flags[i] & BULLET_STEP_LIVE, 0);
    }

    /// LOOP 重新武装 STEP 时再次置位。
    /// 注：同上，STEP 的扩展槽须显式占位，否则只给 3 槽时 LOOP 目标/SET_SPRITE 的槽位号
    /// 会和实际发射序错位（第 2 个字面量会被当成 STEP 的扩展槽吃掉）。沿用
    /// `loop_rearms_step_from_new_start` 的写法：主/扩展槽占位/SET_SPRITE(wait)/LOOP。
    #[test]
    fn step_live_bit_rearmed_by_loop() {
        use crate::bullets::BULLET_STEP_LIVE;
        let mut w = crate::step::World::new(1);
        let i = xf_bullet(
            &mut w,
            &[
                slot(0, OP_STEP_SPEED, Fx::from_int(2).raw(), 1), // 槽0：主，1 帧（wait 0）
                slot(0, OP_END, 0, 0),                            // 槽1：扩展槽占位
                slot(3, OP_SET_SPRITE, 0, 0),                     // 槽2，wait 3
                slot(0, OP_LOOP, 0, 2), // 槽3：跳回槽 0，count=2（跳一次）
            ],
        );
        let mut seen_clear_then_set = false;
        let mut was_clear = false;
        for f in 0..10u32 {
            crate::world::test_support::step_t(&mut w, &InputFrame::empty(f));
            let live = w.body.bullets.flags[i] & BULLET_STEP_LIVE != 0;
            if was_clear && live {
                seen_clear_then_set = true;
            }
            was_clear = !live;
        }
        assert!(seen_clear_then_set, "LOOP 重新武装后位应再次置上");
    }
}
