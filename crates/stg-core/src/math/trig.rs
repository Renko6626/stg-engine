//! `sin/cos/sincos` —— 查 sin 四分之一波表（16385 × Q16.16），四象限对称重建（I2）。
//! 表字节由 `stg-harness bake-tables` 用 f64 生成并 commit；此处只按字节消费。
//!
//! 重建约定（契约）：`SIN_QUARTER[i] = round_ties_even(sin(i·(π/2)/16384)·65536)`，i ∈ 0..=16384。
//! ```text
//! sin(a): quad = a>>14 (0..3), idx = a & 0x3FFF (0..16383)
//!   quad 0: +SIN_QUARTER[idx]
//!   quad 1: +SIN_QUARTER[16384 - idx]
//!   quad 2: -SIN_QUARTER[idx]
//!   quad 3: -SIN_QUARTER[16384 - idx]
//! cos(a) = sin(a + π/2)
//! ```

use crate::math::codec::decode_i32;
use crate::math::{Angle, Fx};

/// `SIN_QUARTER[i] = round_ties_even(sin(i·(π/2)/16384)·65536)`，i ∈ 0..=16384。
pub(crate) static SIN_QUARTER: [i32; 16385] = decode_i32(include_bytes!("tables/sin_quarter.bin"));

/// 正弦：入 `Angle`（BAM）出 `Fx`（Q16.16）。纯无分支对称重建，避免随机角度象限分支误预测。
#[inline]
pub fn sin(a: Angle) -> Fx {
    let raw = a.raw();
    let q = raw >> 14;
    let idx = (raw & 0x3FFF) as usize;
    let tbl_idx = if (q & 1) == 0 { idx } else { 16384 - idx };
    let mag = SIN_QUARTER[tbl_idx];
    let v = if (q & 2) != 0 { -mag } else { mag };
    Fx::from_raw(v)
}

/// 余弦：`cos(a) = sin(a + π/2)`。
#[inline]
pub fn cos(a: Angle) -> Fx {
    sin(a.add(Angle::QUARTER))
}

/// 同时求 `(sin, cos)`：共享 `idx` 与 `16384 - idx` 两次并行查表，无分支选象限与符号。
#[inline]
pub fn sincos(a: Angle) -> (Fx, Fx) {
    let raw = a.raw();
    let q = raw >> 14;
    let idx = (raw & 0x3FFF) as usize;
    let v0 = SIN_QUARTER[idx];
    let v1 = SIN_QUARTER[16384 - idx];
    let flip = (q & 1) != 0;
    let s_mag = if flip { v1 } else { v0 };
    let c_mag = if flip { v0 } else { v1 };
    let s = if (q & 2) != 0 { -s_mag } else { s_mag };
    let c = if (q.wrapping_add(1) & 2) != 0 {
        -c_mag
    } else {
        c_mag
    };
    (Fx::from_raw(s), Fx::from_raw(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cardinal_points_exact() {
        assert_eq!(sin(Angle::ZERO), Fx::ZERO);
        assert_eq!(sin(Angle::QUARTER), Fx::ONE); // sin(π/2) = 1
        assert_eq!(sin(Angle::HALF), Fx::ZERO); // sin(π) = 0
        assert_eq!(sin(Angle::THREE_QUARTER), -Fx::ONE); // sin(3π/2) = -1
        assert_eq!(cos(Angle::ZERO), Fx::ONE);
        assert_eq!(cos(Angle::QUARTER), Fx::ZERO);
        assert_eq!(cos(Angle::HALF), -Fx::ONE);
    }

    #[test]
    fn quadrant_symmetry() {
        // sin(π/4) 应 ≈ 0.7071 = 46341 raw（round-half-even 后确切值由表定）
        let s = sin(Angle(8192)).raw();
        assert!((46330..=46350).contains(&s), "sin(π/4) raw = {s}");
        // sin(x) 与 sin(π - x) 相等（quad0 vs quad1 对称）
        assert_eq!(sin(Angle(5000)), sin(Angle::HALF.sub(Angle(5000))));
        // sin(-x) = -sin(x)（用回绕表示 -x）
        assert_eq!(sin(Angle::ZERO.sub(Angle(5000))), -sin(Angle(5000)));
    }

    #[test]
    fn pythagorean_identity() {
        // sin²+cos² ≈ 1（定点近似，容差放宽到 ±8 raw）
        for &a in &[123u16, 7777, 20000, 40000, 60000] {
            let (s, c) = sincos(Angle(a));
            let sum = s * s + c * c;
            let diff = (sum.raw() - Fx::ONE.raw()).abs();
            assert!(diff <= 8, "a={a} sin²+cos²={} diff={diff}", sum.raw());
        }
    }

    #[test]
    fn branchless_sin_and_sincos_exact_all_u16() {
        let ref_sin = |raw: u16| -> i32 {
            let idx = (raw & 0x3FFF) as usize;
            match raw >> 14 {
                0 => SIN_QUARTER[idx],
                1 => SIN_QUARTER[16384 - idx],
                2 => -SIN_QUARTER[idx],
                _ => -SIN_QUARTER[16384 - idx],
            }
        };
        for raw in 0..=u16::MAX {
            let a = Angle(raw);
            let want_s = ref_sin(raw);
            let want_c = ref_sin(raw.wrapping_add(16384));
            assert_eq!(sin(a).raw(), want_s, "sin mismatch at {raw}");
            assert_eq!(cos(a).raw(), want_c, "cos mismatch at {raw}");
            let (s, c) = sincos(a);
            assert_eq!(
                (s.raw(), c.raw()),
                (want_s, want_c),
                "sincos mismatch at {raw}"
            );
        }
    }
}
