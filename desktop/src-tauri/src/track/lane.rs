//! 标准田径场跑道几何。
//!
//! 真实跑道是一圈「直道 + 半圆弯道」，每条道宽 1.22 m；标准的 400 m 场地
//! 内突沿半径 36.50 m、直道 84.39 m，第 8 道外沿半径 46.26 m。
//!
//! 服务端下发的围栏（dzwl）是**整个可跑区域**，比标准 400 m 跑道大一圈
//! （重邮实测：风华 112×197 m、太极 171×232 m、宁静苑 196×109 m），
//! 禁跑区（jpq）是中间的内场。所以这里**不做缩放拟合**，而是直接重建
//! 固定尺寸的标准场：
//!
//! ```text
//!   内突沿半径 R = 36.50 m
//!   直道      S = 84.39 m
//!   道宽      W = 1.22 m，8 条道
//! ```
//!
//! 位置由围栏最小外接矩形（长轴 + 中心）确定，并在 ±8° 内扫描方向，
//! 取「8 条道都完整落在围栏内」的摆放；某条道被围栏或禁跑区切到，
//! 就标记为不可用，换道逻辑会避开。只有在围栏连一条标准道都放不下时
//! （示例内场 / 很小的场地），才退到按围栏缩放的旧拟合方式。

use super::{BBox, Fence};
use crate::geo;
use std::f64::consts::{FRAC_PI_2, PI, TAU};

/// 国际田联标准道宽（米）。
pub const LANE_WIDTH_M: f64 = 1.22;

/// 一条标准跑道最多分几道。
pub const MAX_LANES: usize = 8;

/// 每条跑道横向再细分 5 段（1/5 道宽），用于 1/5~5/5 的变道。
pub const PARTS_PER_LANE: usize = 5;

/// 内突沿最小半径：再小就摆不下弯道。
const KERB_MIN_R_M: f64 = 9.0;

/// 标准 400 m 田径场：内突沿半径（米）。
pub const STANDARD_KERB_R_M: f64 = 36.5;

/// 标准 400 m 田径场：两弯道圆心之间的距离 / 直道长度（米）。
pub const STANDARD_STRAIGHT_M: f64 = 84.39;

/// 缩放兜底时，跑带外沿与围栏之间依次尝试的安全余量（米）。
///
/// 围栏是折线多边形，圆弧被切成了弦：弦到真圆最多凹进 `R(1 − cos(π/n))`，
/// 16 边形就接近 0.9 m。所以余量从 0.1 m 起步逐档加大，取**第一个整条跑带
/// 都合法**的档位 —— 既贴住围栏，又不会让外道落到弦外侧去。
const FIT_MARGINS: [f64; 9] = [0.10, 0.18, 0.28, 0.42, 0.62, 0.90, 1.25, 1.70, 2.30];

/// 直道方向也塞不进围栏（凹多边形）时，整体缩一档再试。
const FIT_SCALES: [f64; 5] = [1.0, 0.90, 0.80, 0.70, 0.60];


/// 校验跑道合法性时沿环线的采样步长（米）。
const LANE_SAMPLE_M: f64 = 4.0;

/// 校验时在跑道中线两侧各探多少米，覆盖整条道宽。
const LANE_PROBE_M: f64 = 0.5;

/// 一条拟合好的跑道。局部坐标系原点在场心，`+x` 是长轴（直道方向），
/// `+y` 是短轴；`theta_y` 是 `+y` 的罗盘方位角。
#[derive(Clone, Debug)]
pub struct Stadium {
    /// 场心经纬度。
    pub center: (f64, f64),
    /// 局部 `+y` 轴的罗盘方位角。
    pub theta_y: f64,
    /// 直道长度（两个弯道圆心之间的距离，米）。
    pub straight: f64,
    /// 内突沿半径 —— 第 1 道的内沿（米）。
    pub kerb_r: f64,
    /// 拟合出的道数。
    pub lanes: usize,
    /// 逐道可用性，下标 0 对应第 1 道。
    pub usable: Vec<bool>,
}

impl Stadium {
    /// 相对内突沿外移 `d` 米跑一整圈的路径长度。
    pub fn perimeter(&self, d: f64) -> f64 {
        2.0 * self.straight + TAU * (self.kerb_r + d)
    }

    /// 第 `lane` 道（1 起）的中线相对内突沿的距离。
    pub fn lane_center(lane: usize) -> f64 {
        (lane as f64 - 0.5) * LANE_WIDTH_M
    }

    /// 第 `lane` 道的（内侧、外侧）边界，相对内突沿的距离。
    pub fn band(lane: usize) -> (f64, f64) {
        (((lane - 1) as f64) * LANE_WIDTH_M, (lane as f64) * LANE_WIDTH_M)
    }

    /// 单个子道（1/5 道宽）的宽度（米）。
    pub fn part_width() -> f64 {
        LANE_WIDTH_M / PARTS_PER_LANE as f64
    }

    /// 整条跑道横向的子道总数（道数 × 5）。
    pub fn sub_lane_count(&self) -> usize {
        self.lanes * PARTS_PER_LANE
    }

    /// 第 `part` 个子道（0 起、全局）的中线距内突沿的米数。
    ///
    /// 第 5 段的中线正好落在所在跑道的中线上：`(k-1)*1.22 + 2.5*0.244`。
    pub fn part_center(part: usize) -> f64 {
        (part as f64 + 0.5) * Self::part_width()
    }

    /// 全局子道 `part` 属于第几道（1 起）。
    pub fn part_lane(part: usize) -> usize {
        part / PARTS_PER_LANE + 1
    }

    /// 全局子道 `part` 是所在道的第几段（1..=5）。
    pub fn part_in_lane(part: usize) -> usize {
        part % PARTS_PER_LANE + 1
    }

    /// 横向位置 `d` 最近子道（0 起、全局）及偏差（米）。
    pub fn nearest_part(&self, d: f64) -> (usize, f64) {
        let total = self.sub_lane_count();
        if total == 0 {
            return (0, d);
        }
        let idx = (d / Self::part_width() - 0.5).round();
        let part = idx.clamp(0.0, (total - 1) as f64) as usize;
        (part, (d - Self::part_center(part)).abs())
    }

    /// 内突沿弧长坐标 `u` + 相对内突沿的距离 `d` → (经纬度, 沿 `+u` 方向的前进方位角)。
    pub fn point(&self, u: f64, d: f64) -> ((f64, f64), f64) {
        let p = self.perimeter(0.0);
        let s = if p > 1e-9 { ((u % p) + p) % p } else { 0.0 };
        let (x, y, local_brg) = self.local_at(s, d);
        (self.to_world(x, y), geo::norm360(self.theta_y + local_brg))
    }

    /// 沿自身跑道前进 `ds` 米时，内突沿弧长坐标 `u` 该走多少。
    ///
    /// 直道上两者相等；弯道上跑者走的半径是 `kerb_r + d`，
    /// 同样的圆心角对应的内突沿弧长更短，比例 `kerb_r / (kerb_r + d)`。
    pub fn du_for(&self, u: f64, d: f64, ds: f64) -> f64 {
        if self.is_bend(u) {
            ds * self.kerb_r / (self.kerb_r + d).max(0.1)
        } else {
            ds
        }
    }

    /// `u` 是否落在弯道段。
    pub fn is_bend(&self, u: f64) -> bool {
        let p = self.perimeter(0.0);
        if p <= 1e-9 {
            return false;
        }
        let s = ((u % p) + p) % p;
        let ta = self.straight;
        let bend = PI * self.kerb_r;
        (s >= ta && s < ta + bend) || s >= 2.0 * ta + bend
    }

    /// 逐秒站位的合法性：中线两侧各探一段，任何一处越界或压禁区就算这道不可用。
    pub fn lane_usable(&self, lane: usize, ctx: &Fence) -> bool {
        let (lo, hi) = Self::band(lane);
        let d = Self::lane_center(lane);
        // 先测中线，再测两侧：中线就不合法时直接短路。
        let probes = [
            d,
            (d - LANE_PROBE_M).clamp(lo + 0.05, hi - 0.05),
            (d + LANE_PROBE_M).clamp(lo + 0.05, hi - 0.05),
        ];
        let per = self.perimeter(d).max(1.0);
        let steps = ((per / LANE_SAMPLE_M).ceil() as usize).max(8);
        for i in 0..steps {
            let u = per * i as f64 / steps as f64;
            for probe in probes {
                let ((lat, lon), _) = self.point(u, probe);
                if !ctx.valid(lat, lon) {
                    return false;
                }
            }
        }
        true
    }

    /// 点到跑道中线的横向距离（相对内突沿的米数，正值在跑道带内）。
    ///
    /// 用来把生成的 GPS 点反算回「第几道 + 偏离多少」，
    /// 既做贴线率统计，也做严格的中线偏差断言。
    pub fn lateral_offset(&self, lat: f64, lon: f64) -> f64 {
        let r = geo::hav(self.center.0, self.center.1, lat, lon);
        let brg = geo::bearing(self.center.0, self.center.1, lat, lon);
        let local = (brg - self.theta_y).to_radians();
        let x = r * local.sin(); // 长轴分量
        let y = r * local.cos(); // 短轴分量
        let half = self.straight / 2.0;
        let nearest = if x.abs() <= half {
            (x, 0.0)
        } else if x > 0.0 {
            (half, 0.0)
        } else {
            (-half, 0.0)
        };
        let dx = x - nearest.0;
        let dy = y - nearest.1;
        (dx * dx + dy * dy).sqrt() - self.kerb_r
    }

    /// 局部坐标 (x, y)（单位米，x 长轴、y 短轴）→ 经纬度。
    fn to_world(&self, x: f64, y: f64) -> (f64, f64) {
        let r = (x * x + y * y).sqrt();
        if r < 1e-9 {
            return self.center;
        }
        // 局部点的罗盘角：atan2(east, north)，基点取 `+y` 轴。
        let brg = geo::norm360(self.theta_y + x.atan2(y).to_degrees());
        geo::offset(self.center.0, self.center.1, r, brg)
    }

    /// 内突沿弧长 → 局部坐标 + 局部罗盘方位角。
    ///
    /// 布局（逆时针一圈）：下直道 → 右弯 → 上直道 → 左弯。
    fn local_at(&self, s: f64, d: f64) -> (f64, f64, f64) {
        let r = self.kerb_r;
        let a = self.straight / 2.0;
        let ta = self.straight;
        let bend = PI * r;
        let rr = r + d;

        if s < ta {
            // 下直道：(-a, -r) → (a, -r)，向东跑；外侧是更负的 y。
            (-a + s, -rr, 90.0)
        } else if s < ta + bend {
            // 右弯：圆心 (a, 0)，θ 从 -90° 走到 +90°。
            let th = -FRAC_PI_2 + (s - ta) / r;
            (a + rr * th.cos(), rr * th.sin(), bend_brg(th))
        } else if s < 2.0 * ta + bend {
            // 上直道：(a, r) → (-a, r)，向西跑。
            (a - (s - ta - bend), rr, 270.0)
        } else {
            // 左弯：圆心 (-a, 0)，θ 从 +90° 走到 +270°。
            let th = FRAC_PI_2 + (s - 2.0 * ta - bend) / r;
            (-a + rr * th.cos(), rr * th.sin(), bend_brg(th))
        }
    }
}

/// 弯道上 (cosθ, sinθ) 外法线方向处的切线罗盘角。
fn bend_brg(th: f64) -> f64 {
    geo::norm360((-th.sin()).atan2(th.cos()).to_degrees())
}

/// 用围栏重建一条标准 400 m 跑道。
///
/// 真实场地的围栏是**整个可跑区域**（风华 112×197 m、太极 171×232 m），
/// 不是跑道外沿；禁跑区（jpq）是中间的内场。所以不能把最外道贴到围栏上 ——
/// 那样 8 条道会整体外扩十几米，和真实跑道完全对不上。
///
/// 做法：
///  1. 取围栏最小外接矩形的长轴方向与中心，在 ±8° 内扫描方向，
///     另试质心 / 禁跑区中心作为候选
///  2. 摆一条**固定尺寸**的标准跑道：内突沿 36.50 m、直道 84.39 m、8 条 1.22 m 道
///  3. 逐道验证：某条道只要完整落在围栏内且不压禁跑区，就是可用道
///  4. 标准场一条道都放不下（示例内场 / 很小的场地）时，才退到「缩放拟合」，
///     逐档缩小到能塞进围栏为止
pub fn fit(ctx: &Fence) -> Stadium {
    let fence = ctx.fence;
    let (clat, clon) = geo::centroid(fence);
    let m_lon = (111_320.0 * clat.to_radians().cos()).max(1.0);
    let m_lat = 111_320.0;

    // 顶点换算到以质心为原点的米制平面（x 向东、y 向北）。
    let pts: Vec<(f64, f64)> = fence
        .iter()
        .map(|&(la, lo)| ((lo - clon) * m_lon, (la - clat) * m_lat))
        .collect();

    let mut theta = min_area_axis(&pts);
    let (_, _, hu, hv) = framed_box(&pts, theta);
    if hu < hv {
        // 长轴要落在 +x 上，否则直道方向会拧 90°。
        theta += FRAC_PI_2;
    }
    let (_, _, hu, hv) = framed_box(&pts, theta);
    let (center, theta_y) = world_pose(&pts, clat, clon, theta);

    // ---- 1) 标准 400 m 场地：固定尺寸，只找位置 ----
    let mut best_std: Option<Stadium> = None;
    let mut best_usable = 0usize;

    // 真实围栏多是手绘折线，最小外接矩形的方向未必就是跑道的真实方向
    // （宁静苑的围栏就斜了一点，按最小外接矩形摆标准场会差一条道）。
    // 所以在长轴 / 短轴附近扫描角度，每个角度都用该方向的外接矩形中心与
    // 长方轴，取「可用道最多」的摆放；θ 本身优先，扫到全 8 道立即返回。
    for base in [theta, theta + FRAC_PI_2] {
        let half = 16i32; // ±8°
        for j in 0..=2 * half {
            let k = if j == 0 {
                0
            } else if j % 2 == 1 {
                (j + 1) / 2
            } else {
                -(j / 2)
            };
            let a = base + k as f64 * 0.5_f64.to_radians();
            let (c, ty) = world_pose(&pts, clat, clon, a);
            let (st, ok) = score_standard(c, ty, ctx);
            if ok == st.lanes {
                return st;
            }
            if ok > best_usable {
                best_usable = ok;
                best_std = Some(st);
            }
        }
    }

    // 方向定了还放不下全 8 道时，再换几个中心试试：围栏质心、禁跑区中心。
    let mut centers: Vec<(f64, f64)> = vec![center, (clat, clon)];
    for ban in ctx.excludes {
        let (blat, blon) = geo::centroid(ban);
        centers.push((blat, blon));
        let b = BBox::of(ban);
        centers.push(((b.min_lat + b.max_lat) * 0.5, (b.min_lon + b.max_lon) * 0.5));
    }
    let mut picked: Vec<(f64, f64)> = Vec::new();
    for c in centers {
        if picked.iter().all(|p| geo::hav(p.0, p.1, c.0, c.1) > 2.0) {
            picked.push(c);
        }
    }
    for c in &picked {
        for ty in [theta_y, geo::norm360(theta_y + 90.0)] {
            let (st, ok) = score_standard(*c, ty, ctx);
            if ok == st.lanes {
                return st;
            }
            if ok > best_usable {
                best_usable = ok;
                best_std = Some(st);
            }
        }
    }

    if let Some(st) = best_std {
        // 标准场型至少有一条完整可用的道 —— 保留精确的标准几何，
        // 被围栏 / 禁跑区占掉的道标记为不可用，换道逻辑会避开它们。
        return st;
    }

    // ---- 2) 围栏连一条标准道都放不下：才缩放拟合 ----
    let mut best_effort: Option<Stadium> = None;
    for scale in FIT_SCALES {
        for margin in FIT_MARGINS {
            let hy = hv * scale - margin;
            let hx = hu * scale - margin;
            let Some(mut st) = build_at(center, theta_y, hx, hy) else {
                break; // 余量只会越加越大，这一档已经放不下，后面更放不下
            };
            st.usable = (1..=st.lanes).map(|n| st.lane_usable(n, ctx)).collect();

            let ok = st.usable.iter().filter(|b| **b).count();
            if ok == st.lanes {
                // 整条跑带都合法：最贴围栏的这一版就是它。
                return st;
            }
            if ok > 0 && best_effort.is_none() {
                best_effort = Some(st);
            }
        }
    }

    match best_effort {
        Some(st) => st,
        None => {
            // 围栏又小又怪：退到单道圆环，至少保证几何连续。
            let hy = (hv * 0.5).max(KERB_MIN_R_M);
            Stadium {
                center,
                theta_y,
                straight: 0.0,
                kerb_r: hy.max(4.0),
                lanes: 1,
                usable: vec![true],
            }
        }
    }
}

/// 给定外接矩形方向 `a`，求该方向外接矩形中心的世界坐标与局部 `+y` 的方位角。
fn world_pose(pts: &[(f64, f64)], clat: f64, clon: f64, a: f64) -> ((f64, f64), f64) {
    let (cu, cv, _, _) = framed_box(pts, a);
    let (cs, sn) = (a.cos(), a.sin());
    let east = cu * cs - cv * sn;
    let north = cu * sn + cv * cs;
    let r = (east * east + north * north).sqrt();
    let c = if r > 1e-9 {
        geo::offset(clat, clon, r, geo::atan2_deg(east, north))
    } else {
        (clat, clon)
    };
    (c, geo::norm360((-sn).atan2(cs).to_degrees()))
}

/// 按标准尺寸摆一条跑道并数出可用道数。
fn score_standard(center: (f64, f64), theta_y: f64, ctx: &Fence) -> (Stadium, usize) {
    let mut st = standard_at(center, theta_y);
    st.usable = (1..=st.lanes).map(|n| st.lane_usable(n, ctx)).collect();
    let ok = st.usable.iter().filter(|b| **b).count();
    (st, ok)
}

/// 固定尺寸的标准 400 m 场地：内突沿 36.50 m、直道 84.39 m、8 道。
fn standard_at(center: (f64, f64), theta_y: f64) -> Stadium {
    Stadium {
        center,
        theta_y,
        straight: STANDARD_STRAIGHT_M,
        kerb_r: STANDARD_KERB_R_M,
        lanes: MAX_LANES,
        usable: Vec::new(),
    }
}

/// 给定额定外接半长 / 半宽，摆一条跑道；摆不下返回 `None`。
fn build_at(center: (f64, f64), theta_y: f64, hx: f64, hy: f64) -> Option<Stadium> {
    if hy <= KERB_MIN_R_M * 0.55 || hx <= 1.0 {
        return None;
    }
    let lanes = (((hy - KERB_MIN_R_M) / LANE_WIDTH_M).floor() as i64)
        .clamp(1, MAX_LANES as i64) as usize;
    let kerb_r = hy - lanes as f64 * LANE_WIDTH_M;
    if kerb_r < KERB_MIN_R_M * 0.45 {
        return None;
    }
    Some(Stadium {
        center,
        theta_y,
        straight: (2.0 * (hx - hy)).max(0.0),
        kerb_r,
        lanes,
        usable: Vec::new(),
    })
}

/// 主成分方向：长轴初值。
fn pca_axis(pts: &[(f64, f64)]) -> f64 {
    let n = pts.len().max(1) as f64;
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for &(x, y) in pts {
        sxx += x * x;
        syy += y * y;
        sxy += x * y;
    }
    let (sxx, syy, sxy) = (sxx / n, syy / n, sxy / n);
    0.5 * (2.0 * sxy).atan2(sxx - syy)
}

/// 让外接矩形面积最小的轴：主成分方向附近粗搜 + 细搜。
///
/// 最小外接矩形比纯主成分稳：服务端下发的多边形顶点疏密不均时，
/// 主成分会被点数多的那一段拽偏，最小面积则直接看几何外廓。
fn min_area_axis(pts: &[(f64, f64)]) -> f64 {
    let mut alpha = pca_axis(pts);
    for &(range_deg, step_deg) in &[(12.0_f64, 0.5_f64), (0.5, 0.05)] {
        let half = (range_deg / step_deg).round() as i32;
        let mut best = alpha;
        let mut best_area = f64::MAX;
        for i in 0..=(2 * half) {
            let a = alpha + (i - half) as f64 * step_deg.to_radians();
            let (_, _, hu, hv) = framed_box(pts, a);
            let area = hu * hv;
            if area < best_area {
                best_area = area;
                best = a;
            }
        }
        alpha = best;
    }
    alpha
}

/// 在旋转 `theta` 的坐标系里取 (中心 u, 中心 v, 半长, 半宽)。
fn framed_box(pts: &[(f64, f64)], theta: f64) -> (f64, f64, f64, f64) {
    let (cs, sn) = (theta.cos(), theta.sin());
    let (mut min_u, mut max_u) = (f64::MAX, f64::MIN);
    let (mut min_v, mut max_v) = (f64::MAX, f64::MIN);
    for &(x, y) in pts {
        let u = x * cs + y * sn;
        let v = -x * sn + y * cs;
        if u < min_u {
            min_u = u;
        }
        if u > max_u {
            max_u = u;
        }
        if v < min_v {
            min_v = v;
        }
        if v > max_v {
            max_v = v;
        }
    }
    (
        (min_u + max_u) * 0.5,
        (min_v + max_v) * 0.5,
        (max_u - min_u) * 0.5,
        (max_v - min_v) * 0.5,
    )
}
