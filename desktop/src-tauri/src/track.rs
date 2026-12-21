//! 轨迹生成：标准跑道分道 / 换道避让事件 / 配速事件 / 多尺度 GPS 噪声。
//!
//! 与原 Kotlin 实现同构，但把「在围栏里画一个椭圆环」换成了
//! **在一条标准田径场上按跑道跑**：
//!
//!  1. [`lane`] 把围栏拟合成「直道 + 半圆弯道」的标准跑道，并按 1.22 m
//!     切出第 1 ~ 8 道；每个点都能用 (内突沿弧长, 相对内突沿的横向距离) 精确定位
//!  2. [`events`] 生成横向 / 纵向两条时间线：换道、避让、加速、减速、停顿
//!  3. 本模块按 1 Hz 采样：速度经加速度限幅后积分成弧长，落在跑道中线上，
//!     再叠多尺度 AR(1) GPS 噪声，越界只回缩噪声那一截，保住跑道形状
//!
//! 关键约束：
//!  * 采样点数由「配速 × 距离」锁死，二分反解速度尺度，使实测距离等于目标距离
//!  * 横向位置恒在所选跑道带宽内；GPS 横向噪声被夹在 0.45 m 以内
//!  * 换道是 3~7 秒的半周期余弦，两端横向速度为 0，不会出现横着瞬移

use crate::geo;
use crate::rng::Rng;

mod events;
mod lane;

use events::Plan;
use lane::Stadium;

/// 平均配速相对目标值允许偏离多少秒/公里。
pub const DEFAULT_PACE_TOLERANCE_SEC: f64 = 20.0;

const MAX_PACE_FIX_ATTEMPTS: usize = 4;

/// 相邻两点（1 秒）的最大位移。超过这个值就不像跑步，像 GPS 瞬移。
const MAX_STEP_M: f64 = 6.0;

/// 横向 GPS 误差 1σ（米）。半条跑道只有 0.61 m；为了能严格说清「在几道」，
/// 横向误差压到厘米级，再由 `LANE_NOISE_CLAMP_M` 硬夹住。
const LATERAL_SIGMA_M: f64 = 0.020;

/// 横向噪声硬上限（米）：无论 GPS 抖动滑块调到多大，点位横向偏差都不超过它。
const LANE_NOISE_CLAMP_M: f64 = 0.04;

/// 「贴线」判定容差（米）：点落在某条跑道中线 ±0.10 m 内就算贴线。
pub const LANE_LOCK_TOLERANCE_M: f64 = 0.10;

/// AR(1) 噪声的相关系数与强度：几分钟级 / 十几秒 / 一秒级毛糙。
const NOISE_RHO: [f64; 4] = [0.997, 0.970, 0.850, 0.550];
const NOISE_SIGMA: [f64; 4] = [0.50, 0.27, 0.27, 0.33];

/// 把每层 AR 噪声换算成单位方差：`√(1 − ρ²) / σ`。
///
/// 横向量要的是「GPS 横向误差多少米」，不是「AR 原始单位」。
/// 逐层归一再按米重新标定，长时间尺度那层就不会把整条轨迹慢慢推过半条跑道。
const NOISE_LAT_NORM: [f64; 4] = [0.15492, 0.90037, 1.95103, 2.53079];

pub type Poly = Vec<(f64, f64)>;

#[derive(Clone, Debug, serde::Serialize)]
pub struct TrackPoint {
    pub lat: f64,
    pub lon: f64,
    pub sec_offset: i32,
    pub speed: f64,
    pub bearing: f64,
    pub accuracy: f64,
}

/// 这条轨迹「跑成了什么样」：用了哪几条道 / 哪个 1/5 分段、发生了哪些事件。
#[derive(Clone, Debug, serde::Serialize)]
pub struct TrackSummary {
    /// 场地分了几道
    pub lanes: usize,
    /// 每条跑道横向细分为几段（当前 5，即 1/5 道宽）
    pub parts_per_lane: usize,
    /// 起始 / 结束跑道（1 起，1 是最内道）
    pub lane_start: usize,
    pub lane_end: usize,
    /// 起始 / 结束子道在所在道内的序号（1..=5）
    pub lane_part_start: usize,
    pub lane_part_end: usize,
    /// 变道次数（不含避让的两条腿）
    pub lane_changes: usize,
    /// 避让 / 超越次数
    pub dodges: usize,
    /// 慢速变道 / 避让腿（4~7 秒）次数
    pub slow_moves: usize,
    /// 快速变道 / 避让腿（2~3 秒）次数
    pub fast_moves: usize,
    /// 单次变道的最大幅度（1/5 道宽为单位，1..=5）
    pub max_move_parts: usize,
    /// 变道过渡的最短 / 最长耗时（秒）
    pub min_move_secs: usize,
    pub max_move_secs: usize,
    pub accels: usize,
    pub decels: usize,
    pub pauses: usize,
    /// 直道长度（米）
    pub straight_m: f64,
    /// 内突沿半径（米）
    pub kerb_r_m: f64,
    /// 落在某个 1/5 子道中线 ±[`LANE_LOCK_TOLERANCE_M`] 内的点占比
    pub on_lane_ratio: f64,
}

impl TrackSummary {
    fn start_label(&self) -> String {
        format!(
            "第 {} 道 {}/{}",
            self.lane_start, self.lane_part_start, self.parts_per_lane
        )
    }

    fn end_label(&self) -> String {
        format!(
            "第 {} 道 {}/{}",
            self.lane_end, self.lane_part_end, self.parts_per_lane
        )
    }

    /// 一行摘要，给日志与预览用。
    pub fn brief(&self) -> String {
        let start = self.start_label();
        let end = self.end_label();
        let mut s = if start == end {
            start
        } else {
            format!("{} → {}", start, end)
        };
        for (n, name) in [
            (self.lane_changes, "换道"),
            (self.dodges, "避让"),
            (self.slow_moves, "慢变道"),
            (self.fast_moves, "快变道"),
            (self.accels, "加速"),
            (self.decels, "减速"),
            (self.pauses, "停顿"),
        ] {
            if n > 0 {
                s.push_str(&format!(" · {} {}", name, n));
            }
        }
        s.push_str(&format!(" · 贴线 {:.0}%", self.on_lane_ratio * 100.0));
        s
    }

    /// 场地几何一行描述。
    pub fn geometry(&self) -> String {
        format!(
            "{} 道 × {} 分段 · 直道 {:.1} m · 内突沿 {:.1} m",
            self.lanes, self.parts_per_lane, self.straight_m, self.kerb_r_m
        )
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct TrackResult {
    pub points: Vec<TrackPoint>,
    /// 实测平均配速，秒/公里
    pub pace_sec_km: f64,
    pub window_lo: f64,
    pub window_hi: f64,
    /// 采样点数是否为了压进窗口而被调整过
    pub adjusted: bool,
    /// 实际使用的种子（可能因为体检重试而不同于请求的种子）
    pub seed: i64,
    pub summary: TrackSummary,
    /// 标准 400m 场地重建标记（本引擎始终按标准场地重建）
    pub inferred_standard_track: bool,
    /// 8 条跑道中线（预览画参考线用）
    pub track_lanes: Vec<Poly>,
}

impl TrackResult {
    pub fn in_window(&self) -> bool {
        self.pace_sec_km >= self.window_lo && self.pace_sec_km <= self.window_hi
    }
}

/// 轴对齐包围盒：区域判定的快速排除。
#[derive(Clone, Copy)]
struct BBox {
    min_lat: f64,
    max_lat: f64,
    min_lon: f64,
    max_lon: f64,
}

impl BBox {
    fn of(poly: &[(f64, f64)]) -> Self {
        let mut b = BBox {
            min_lat: f64::MAX,
            max_lat: f64::MIN,
            min_lon: f64::MAX,
            max_lon: f64::MIN,
        };
        for &(la, lo) in poly {
            b.min_lat = b.min_lat.min(la);
            b.max_lat = b.max_lat.max(la);
            b.min_lon = b.min_lon.min(lo);
            b.max_lon = b.max_lon.max(lo);
        }
        b
    }

    fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.min_lat && lat <= self.max_lat && lon >= self.min_lon && lon <= self.max_lon
    }
}

/// 环线 / 起点的合法性判定上下文
///
/// 每条跑道的合法性要判上百次，先过包围盒再走射线法：
/// 禁跑区通常很小，绝大多数点一次比较就排除了。
pub(crate) struct Fence<'a> {
    fence: &'a [(f64, f64)],
    fence_box: BBox,
    excludes: &'a [Vec<(f64, f64)>],
    ban_boxes: Vec<BBox>,
}

impl<'a> Fence<'a> {
    fn new(fence: &'a [(f64, f64)], excludes: &'a [Vec<(f64, f64)>]) -> Self {
        Self {
            fence,
            fence_box: BBox::of(fence),
            excludes,
            ban_boxes: excludes.iter().map(|e| BBox::of(e)).collect(),
        }
    }

    fn valid(&self, lat: f64, lon: f64) -> bool {
        if !self.fence_box.contains(lat, lon) || !geo::point_in_poly(lat, lon, self.fence) {
            return false;
        }
        for (e, b) in self.excludes.iter().zip(&self.ban_boxes) {
            if b.contains(lat, lon) && geo::point_in_poly(lat, lon, e) {
                return false;
            }
        }
        true
    }
}

/// 预览用：每条跑道中线的一圈点列。
fn lane_rings(st: &Stadium) -> Vec<Poly> {
    (1..=st.lanes)
        .map(|lane| {
            let d = Stadium::lane_center(lane);
            let per = st.perimeter(d);
            (0..180)
                .map(|i| st.point(per * i as f64 / 180.0, d).0)
                .collect()
        })
        .collect()
}

/// 生成一条落在围栏内、贴着某条跑道、配速精确的轨迹。
#[allow(clippy::too_many_arguments)]
pub fn generate(
    poly: &[(f64, f64)],
    excludes: &[Vec<(f64, f64)>],
    pace_sec_km: f64,
    target_m: f64,
    noise: f64,
    seed: i64,
    pace_tolerance_sec: f64,
    burrs: bool,
) -> Result<TrackResult, String> {
    if poly.len() < 3 {
        return Err("区域多边形至少需要 3 个顶点".into());
    }
    if pace_sec_km.is_nan() || pace_sec_km <= 0.0 {
        return Err("配速必须为正数".into());
    }

    let fence = dedupe(poly);
    let bans: Vec<Poly> = excludes
        .iter()
        .map(|e| dedupe(e))
        .filter(|e| e.len() >= 3)
        .collect();
    let (wlo, whi) = pace_window(pace_sec_km, pace_tolerance_sec);
    let ctx = Fence::new(&fence, &bans);

    // 围栏 → 标准跑道几何（直道 + 弯道 + 1.22 m 分道）
    let stadium = lane::fit(&ctx);

    // 采样点数由「配速 × 距离」唯一确定（时长是硬约束）
    let mut n = ((target_m * pace_sec_km / 1000.0).round() as i64).max(2) as usize;
    let mut adjusted = false;
    let mut points: Vec<TrackPoint> = Vec::new();
    let mut plan: Option<Plan> = None;
    let mut pace = 0.0;

    for _ in 0..MAX_PACE_FIX_ATTEMPTS {
        let p = events::plan(n, &stadium, seed);
        let built = build(&stadium, n, &p, target_m, noise, seed, &ctx, burrs);
        pace = pace_of(&built);
        points = built;
        plan = Some(p);

        if pace >= wlo && pace <= whi {
            break;
        }
        // 飘出窗口：按配速比例反推该用多少秒
        let ratio = pace / pace_sec_km;
        let next = ((n as f64 / ratio).round() as i64).clamp(2, (n as i64) * 4 + 8) as usize;
        if next == n {
            break;
        }
        n = next;
        adjusted = true;
    }

    let p = plan.unwrap_or_else(|| events::plan(n, &stadium, seed));
    let slow_moves = p.move_events.iter().filter(|e| !e.fast).count();
    let fast_moves = p.move_events.iter().filter(|e| e.fast).count();
    let max_move_parts = p
        .move_events
        .iter()
        .map(|e| e.to.abs_diff(e.from))
        .max()
        .unwrap_or(0);
    let min_move_secs = p.move_events.iter().map(|e| e.dur).min().unwrap_or(0);
    let max_move_secs = p.move_events.iter().map(|e| e.dur).max().unwrap_or(0);
    let on_lane = points
        .iter()
        .filter(|pt| {
            let off = stadium.lateral_offset(pt.lat, pt.lon);
            stadium.nearest_part(off).1 <= LANE_LOCK_TOLERANCE_M
        })
        .count();
    let summary = TrackSummary {
        lanes: stadium.lanes,
        parts_per_lane: lane::PARTS_PER_LANE,
        lane_start: p.lane_start,
        lane_end: p.lane_end,
        lane_part_start: p.part_start,
        lane_part_end: p.part_end,
        lane_changes: p.stats.lane_changes,
        dodges: p.stats.dodges,
        slow_moves,
        fast_moves,
        max_move_parts,
        min_move_secs,
        max_move_secs,
        accels: p.stats.accels,
        decels: p.stats.decels,
        pauses: p.stats.pauses,
        straight_m: stadium.straight,
        kerb_r_m: stadium.kerb_r,
        on_lane_ratio: on_lane as f64 / points.len().max(1) as f64,
    };

    Ok(TrackResult {
        points,
        pace_sec_km: pace,
        window_lo: wlo,
        window_hi: whi,
        adjusted,
        seed,
        summary,
        inferred_standard_track: true,
        track_lanes: lane_rings(&stadium),
    })
}

/// 轨迹体检：只做「物理上像不像人跑」的硬指标，不假装能过所有反作弊。
#[derive(Clone, Copy, Debug)]
pub struct Realism {
    /// 相邻点最大位移（米）；1Hz 采样下也是最大瞬时速度 m/s
    pub max_speed_mps: f64,
    /// 相邻点速度差（m/s²）
    pub max_accel_mps2: f64,
    /// 近似静止点占比（每秒位移 < 0.15m）
    pub stationary_ratio: f64,
}

pub fn realism(pts: &[TrackPoint]) -> Realism {
    let mut max_speed = 0.0f64;
    let mut max_accel = 0.0f64;
    let mut stationary = 0usize;
    let mut prev = 0.0f64;
    for w in pts.windows(2) {
        let d = geo::hav(w[0].lat, w[0].lon, w[1].lat, w[1].lon);
        max_speed = max_speed.max(d);
        max_accel = max_accel.max((d - prev).abs());
        if d < 0.15 {
            stationary += 1;
        }
        prev = d;
    }
    let denom = pts.len().saturating_sub(1).max(1) as f64;
    Realism {
        max_speed_mps: max_speed,
        max_accel_mps2: max_accel,
        stationary_ratio: stationary as f64 / denom,
    }
}

/// 阈值故意放得很宽：只拦「明显不像人」的轨迹（瞬移、剧烈抽动、长时间不动），
/// 不拿它当反作弊承诺。
pub fn realism_ok(r: &Realism) -> bool {
    r.max_speed_mps <= 8.0 && r.max_accel_mps2 <= 6.0 && r.stationary_ratio <= 0.25
}

/// 同一个种子先跑一遍；体检不过就换几个派生种子重试，返回第一个通过体检的，
/// 都不通过则返回得分最好的那一条（不阻断打卡）。
#[allow(clippy::too_many_arguments)]
pub fn generate_best(
    poly: &[(f64, f64)],
    excludes: &[Vec<(f64, f64)>],
    pace_sec_km: f64,
    target_m: f64,
    noise: f64,
    seed: i64,
    pace_tolerance_sec: f64,
    burrs: bool,
) -> Result<TrackResult, String> {
    let mut best: Option<(TrackResult, f64)> = None;
    let mut last_err = String::new();

    for k in 0..4i64 {
        let s = seed.wrapping_add(k.wrapping_mul(0x9E37_79B9_7F4A_7C15_u64 as i64));
        match generate(
            poly,
            excludes,
            pace_sec_km,
            target_m,
            noise,
            s,
            pace_tolerance_sec,
            burrs,
        ) {
            Ok(mut r) => {
                let a = realism(&r.points);
                let score = a.max_speed_mps * 10.0 + a.max_accel_mps2;
                r.seed = s;
                if realism_ok(&a) {
                    return Ok(r);
                }
                if best.as_ref().map_or(true, |(_, b)| score < *b) {
                    best = Some((r, score));
                }
            }
            Err(e) => last_err = e,
        }
    }

    best.map(|(r, _)| r).ok_or_else(|| {
        if last_err.is_empty() {
            "轨迹生成失败".to_string()
        } else {
            last_err
        }
    })
}

/// 按场地生成（与旧接口保持兼容；标准场地重建对任何场地都适用）。
#[allow(clippy::too_many_arguments)]
pub fn generate_for_place(
    _place_code: &str,
    poly: &[(f64, f64)],
    excludes: &[Vec<(f64, f64)>],
    pace_sec_km: f64,
    target_m: f64,
    noise: f64,
    seed: i64,
    pace_tolerance_sec: f64,
    burrs: bool,
) -> Result<TrackResult, String> {
    generate_best(
        poly,
        excludes,
        pace_sec_km,
        target_m,
        noise,
        seed,
        pace_tolerance_sec,
        burrs,
    )
}

/// 平均配速允许窗口（秒/公里）。
pub fn pace_window(pace_sec_km: f64, tol: f64) -> (f64, f64) {
    let t = tol.abs();
    ((pace_sec_km - t).max(60.0), pace_sec_km + t)
}

pub fn pace_of(pts: &[TrackPoint]) -> f64 {
    if pts.len() < 2 {
        return 0.0;
    }
    let d = distance_of(pts);
    if d > 0.0 {
        (pts.len() - 1) as f64 / (d / 1000.0)
    } else {
        0.0
    }
}

pub fn distance_of(pts: &[TrackPoint]) -> f64 {
    let mut s = 0.0;
    for i in 0..pts.len().saturating_sub(1) {
        s += geo::hav(pts[i].lat, pts[i].lon, pts[i + 1].lat, pts[i + 1].lon);
    }
    s
}

/// 15 秒滚动窗口的配速 (最快, 最慢)，秒/公里。
#[allow(dead_code)]
pub fn window_pace_range(pts: &[TrackPoint], win: usize) -> (f64, f64) {
    if pts.len() <= win + 1 {
        return (0.0, 0.0);
    }
    let mut fastest = f64::MAX;
    let mut slowest: f64 = 0.0;
    for i in 0..=(pts.len() - 1 - win) {
        let mut seg = 0.0;
        for k in i..(i + win) {
            seg += geo::hav(pts[k].lat, pts[k].lon, pts[k + 1].lat, pts[k + 1].lon);
        }
        if seg <= 0.1 {
            continue;
        }
        let p = win as f64 / (seg / 1000.0);
        if p < fastest {
            fastest = p;
        }
        if p > slowest {
            slowest = p;
        }
    }
    if fastest == f64::MAX {
        return (0.0, 0.0);
    }
    (fastest, slowest)
}

pub fn fmt_pace(sec_per_km: f64) -> String {
    if sec_per_km <= 0.0 || sec_per_km > 3600.0 {
        return "--".to_string();
    }
    let m = (sec_per_km / 60.0) as i64;
    let s = (sec_per_km % 60.0) as i64;
    format!("{}'{:02}\"", m, s)
}

/// 统计：围栏内比例、禁跑区点数。
pub fn audit(pts: &[TrackPoint], fence: &[(f64, f64)], excludes: &[Vec<(f64, f64)>]) -> String {
    let inside = pts
        .iter()
        .filter(|p| geo::point_in_poly(p.lat, p.lon, fence))
        .count();
    let banned = pts
        .iter()
        .filter(|p| excludes.iter().any(|e| geo::point_in_poly(p.lat, p.lon, e)))
        .count();
    format!(
        "围栏内 {}/{} = {:.2}% | 禁跑区 {} 点",
        inside,
        pts.len(),
        inside as f64 * 100.0 / pts.len().max(1) as f64,
        banned
    )
}

// ------------------------------------------------------------------ 基础

/// 去掉重复顶点（服务器下发的多边形经常有连续重复点）。
fn dedupe(poly: &[(f64, f64)]) -> Poly {
    let mut out: Poly = Vec::with_capacity(poly.len());
    for p in poly {
        match out.last() {
            Some(last) if last.0 == p.0 && last.1 == p.1 => {}
            _ => out.push(*p),
        }
    }
    if out.len() > 1 {
        let first = out[0];
        let last = *out.last().unwrap();
        if first.0 == last.0 && first.1 == last.1 {
            out.pop();
        }
    }
    out
}

/// 沿「该点 → 质心」连线二分逼近边界，把越界点拉回围栏内。
fn clamp_to_fence(lat: f64, lon: f64, fence: &[(f64, f64)]) -> (f64, f64) {
    if fence.len() < 3 {
        return (lat, lon);
    }
    if geo::point_in_poly(lat, lon, fence) {
        return (lat, lon);
    }
    let (clat, clon) = geo::centroid(fence);
    // 质心本身不在围栏里（凹多边形）就没法这么拉
    if !geo::point_in_poly(clat, clon, fence) {
        return (lat, lon);
    }
    let mut lo = 0.0;
    let mut hi = 1.0;
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        let mlat = clat + (lat - clat) * mid;
        let mlon = clon + (lon - clon) * mid;
        if geo::point_in_poly(mlat, mlon, fence) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let t = (lo * 0.995).clamp(0.0, 1.0);
    (clat + (lat - clat) * t, clon + (lon - clon) * t)
}

/// 把噪声点收回到合法范围，但只收噪声那一截，保留原有走向。
///
/// `base` 是这条跑道上的基准点 —— 一定合法；越界只会发生在 GPS 噪声上，
/// 所以二分「基准点 → 噪声点」正好只削掉噪声，跑道形状原样保留。
fn tolerate(base: (f64, f64), q: (f64, f64), ctx: &Fence) -> (f64, f64) {
    if ctx.valid(q.0, q.1) {
        return q;
    }
    if !ctx.valid(base.0, base.1) {
        return clamp_to_fence(q.0, q.1, ctx.fence);
    }
    let mut lo = 0.0;
    let mut hi = 1.0;
    for _ in 0..22 {
        let mid = (lo + hi) / 2.0;
        let mlat = base.0 + (q.0 - base.0) * mid;
        let mlon = base.1 + (q.1 - base.1) * mid;
        if ctx.valid(mlat, mlon) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let t = (lo * 0.99).clamp(0.0, 1.0);
    (base.0 + (q.0 - base.0) * t, base.1 + (q.1 - base.1) * t)
}

// ------------------------------------------------------------------ 采样

/// 按 1 Hz 采样：速度限幅后积分弧长，落在跑道中线上，再叠 GPS 噪声。
#[allow(clippy::too_many_arguments)]
fn build(
    st: &Stadium,
    n: usize,
    plan: &Plan,
    target_m: f64,
    noise: f64,
    seed: i64,
    ctx: &Fence,
    burrs: bool,
) -> Vec<TrackPoint> {
    let layers = if burrs { NOISE_RHO.len() } else { 1 };
    // 目标速度基准：距离 / 时长，实际由 `scale` 二分修正
    let base_v = target_m / n.max(1) as f64;
    let period = st.perimeter(0.0).max(1.0);

    let emit = |scale: f64| -> Vec<TrackPoint> {
        let target: Vec<f64> = plan.mult.iter().map(|m| base_v * scale * m).collect();
        let v = events::rate_limit(&target);

        let mut rnd = Rng::new(seed);
        let mut rnd_acc = Rng::new(seed.wrapping_mul(31).wrapping_add(7));
        let mut rnd_geo = Rng::new(seed.wrapping_mul(2_246_822_519).wrapping_add(12_345));
        // 起跑位置沿环线随机，方向也随机：同一条跑道能跑出不同的圈。
        let dir = if rnd_geo.boolean() { 1.0 } else { -1.0 };
        let u0 = rnd_geo.uniform(0.0, period);

        let mut perr = vec![0.0; layers];
        let mut aerr = vec![0.0; layers];
        let mut u = u0;
        let mut lat = vec![0.0; n];
        let mut lon = vec![0.0; n];
        let mut pew = vec![0.0; n];

        for i in 0..n {
            let d = plan.d[i];
            let ((plat, plon), fwd) = st.point(u, d);
            let hdg = if dir > 0.0 {
                fwd
            } else {
                geo::norm360(fwd + 180.0)
            };

            // 多尺度 AR(1)：低频漂移 + 高频毛糙
            let mut lat_units = 0.0;
            let mut fwd_noise = 0.0;
            for c in 0..layers {
                perr[c] = NOISE_RHO[c] * perr[c] + rnd.uniform(-1.0, 1.0) * noise * NOISE_SIGMA[c];
                aerr[c] = NOISE_RHO[c] * aerr[c] + rnd.uniform(-1.0, 1.0) * noise * NOISE_SIGMA[c];
                lat_units += perr[c] * NOISE_LAT_NORM[c];
                fwd_noise += aerr[c] * 0.30;
            }
            // 横向：归一到单位方差再按米标定，然后夹在跑道内
            let denom = (layers as f64 / 3.0).sqrt() * noise.max(1e-6);
            let lat_noise = ((lat_units / denom) * LATERAL_SIGMA_M * (noise / 0.6).clamp(0.0, 2.0))
                .clamp(-LANE_NOISE_CLAMP_M, LANE_NOISE_CLAMP_M);

            let q = geo::offset(plat, plon, lat_noise, geo::norm360(hdg + 90.0 * dir));
            let q = geo::offset(q.0, q.1, fwd_noise, hdg);
            let mut c = tolerate((plat, plon), q, ctx);

            // 单秒位移封顶：偶尔叠出来的大跳会变成「瞬移」，这里把它拉回上一帧。
            if i > 0 {
                let prev = (lat[i - 1], lon[i - 1]);
                let gap = geo::hav(prev.0, prev.1, c.0, c.1);
                if gap > MAX_STEP_M {
                    let t = MAX_STEP_M / gap;
                    let pulled = (prev.0 + (c.0 - prev.0) * t, prev.1 + (c.1 - prev.1) * t);
                    c = tolerate(prev, pulled, ctx);
                }
            }

            lat[i] = c.0;
            lon[i] = c.1;
            pew[i] = lat_noise;

            u += dir * st.du_for(u, d, v[i]);
        }

        // speed / bearing 从最终坐标反推，保证字段与轨迹自洽
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let j = if i < n - 1 { i + 1 } else { i.saturating_sub(1) };
            let seg = geo::hav(lat[i], lon[i], lat[j], lon[j]);
            let brg = if i < n - 1 {
                geo::bearing(lat[i], lon[i], lat[j], lon[j])
            } else if n > 1 {
                geo::bearing(lat[j], lon[j], lat[i], lon[i])
            } else {
                0.0
            };
            // 刚开跑时 GPS 还在收敛，精度字段略差；最后几个点也放宽一点。
            let warm_gps = if i < 10 { (10 - i) as f64 * 0.35 } else { 0.0 };
            let cool_gps = if i + 6 >= n { 0.7 } else { 0.0 };
            let acc = 4.5
                + pew[i].abs() * 0.30
                + rnd_acc.uniform(-1.0, 2.2)
                + warm_gps
                + cool_gps;
            out.push(TrackPoint {
                lat: lat[i],
                lon: lon[i],
                sec_offset: i as i32,
                speed: (seg * 100.0).round() / 100.0,
                bearing: (brg * 10.0).round() / 10.0,
                accuracy: ((acc.clamp(3.0, 18.0)) * 10.0).round() / 10.0,
            });
        }
        out
    };

    // 噪声按秒注入、与步长无关，会把实测距离撑长。二分反解速度尺度。
    if distance_of(&emit(0.0)) >= target_m {
        return emit(0.0);
    }
    let mut lo = 0.0;
    let mut hi = 2.0;
    while distance_of(&emit(hi)) < target_m && hi < 64.0 {
        hi *= 2.0;
    }
    for _ in 0..44 {
        let mid = (lo + hi) / 2.0;
        if distance_of(&emit(mid)) < target_m {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    emit((lo + hi) / 2.0)
}

// ------------------------------------------------------------------ 测试

#[cfg(test)]
mod tests {
    use super::*;

    /// 合成一个约 115m × 100m 的矩形围栏（接近 400m 跑道的内场），GCJ02 坐标。
    fn rect_fence() -> Poly {
        let clat = 29.5330;
        let clon = 106.6050;
        let dlat = 0.00052;
        let dlon = 0.00052;
        vec![
            (clat - dlat, clon - dlon),
            (clat - dlat, clon + dlon),
            (clat + dlat, clon + dlon),
            (clat + dlat, clon - dlon),
        ]
    }

    /// 服务器真实下发的场地多边形（与 Kotlin 版 TrackGenTest 同一份数据）：
    /// dzwl 电子围栏 与 jpq 禁跑区。真实围栏是整个可跑区域，比标准 400 m
    /// 跑道宽得多；禁跑区在中间。
    fn real_venues() -> Vec<(&'static str, Poly, Vec<Poly>)> {
        vec![
        // 风华运动场（16 顶点围栏，15 顶点禁跑区）
        (
            "风华运动场",
            vec![
            (29.532692, 106.608105),
            (29.532871, 106.608176),
            (29.533363, 106.608104),
            (29.533592, 106.608107),
            (29.533707, 106.607374),
            (29.533713, 106.607166),
            (29.533627, 106.607020),
            (29.533197, 106.607033),
            (29.532749, 106.607017),
            (29.532289, 106.607043),
            (29.532065, 106.607032),
            (29.531956, 106.607445),
            (29.531947, 106.607814),
            (29.531952, 106.607986),
            (29.532145, 106.608111),
            (29.532466, 106.608101),
            ],
            vec![
                vec![
                    (29.532769, 106.607824),
                    (29.533107, 106.607843),
                    (29.533293, 106.607835),
                    (29.533417, 106.607734),
                    (29.533403, 106.607527),
                    (29.533345, 106.607373),
                    (29.533219, 106.607323),
                    (29.533012, 106.607303),
                    (29.532650, 106.607330),
                    (29.532462, 106.607380),
                    (29.532362, 106.607479),
                    (29.532323, 106.607624),
                    (29.532385, 106.607769),
                    (29.532528, 106.607824),
                    (29.532717, 106.607841),
                ],
            ],
        ),
        // 太极运动场（4 顶点围栏，11 顶点禁跑区）
        (
            "太极运动场",
            vec![
            (29.533933, 106.608884),
            (29.531893, 106.608970),
            (29.532019, 106.610646),
            (29.533979, 106.610558),
            ],
            vec![
                vec![
                    (29.533214, 106.609447),
                    (29.533071, 106.609473),
                    (29.532917, 106.609468),
                    (29.532626, 106.609486),
                    (29.532506, 106.609612),
                    (29.532533, 106.610029),
                    (29.532691, 106.610093),
                    (29.533146, 106.610060),
                    (29.533421, 106.610058),
                    (29.533549, 106.609690),
                    (29.533457, 106.609455),
                ],
            ],
        ),
        // 宁静苑（5 顶点围栏，0 顶点禁跑区）
        (
            "宁静苑",
            vec![
            (29.530657, 106.606709),
            (29.530609, 106.608438),
            (29.529696, 106.608317),
            (29.529679, 106.606648),
            (29.530394, 106.606416),
            ],
            vec![
            ],
        ),
        ]
    }

    /// 标准 400 m 跑道外沿（第 8 道外线）：直道 84.39 m、外半径 46.26 m。
    fn official_track_fence() -> Poly {
        let clat = 29.5330_f64;
        let clon = 106.6050_f64;
        let m_lat = 111_320.0;
        let m_lon = 111_320.0 * clat.to_radians().cos();
        let half = 84.39 / 2.0;
        let r = 36.5 + 8.0 * lane::LANE_WIDTH_M;
        let steps = 24;
        let mut poly: Vec<(f64, f64)> = Vec::new();
        // 右半圆（-90° → +90°）+ 左半圆（+90° → +270°），两段直道由端点连线补上。
        for i in 0..=steps {
            let a = -std::f64::consts::FRAC_PI_2
                + std::f64::consts::PI * (i as f64 / steps as f64);
            poly.push((clat + r * a.sin() / m_lat, clon + (half + r * a.cos()) / m_lon));
        }
        for i in 0..=steps {
            let a = std::f64::consts::FRAC_PI_2
                + std::f64::consts::PI * (i as f64 / steps as f64);
            poly.push((clat + r * a.sin() / m_lat, clon + (-half + r * a.cos()) / m_lon));
        }
        poly
    }

    fn assert_all_inside(pts: &[TrackPoint], fence: &Poly) {
        for p in pts {
            assert!(
                geo::point_in_poly(p.lat, p.lon, fence),
                "点 ({}, {}) 落在围栏外",
                p.lat,
                p.lon
            );
        }
    }

    #[test]
    fn pace_window_is_clamped() {
        let (lo, hi) = pace_window(345.0, 20.0);
        assert!((lo - 325.0).abs() < 1e-9);
        assert!((hi - 365.0).abs() < 1e-9);
        // 容差大于配速时下界不能到 0
        let (lo2, _) = pace_window(70.0, 40.0);
        assert!(lo2 >= 60.0);
    }

    #[test]
    fn fmt_pace_formats() {
        assert_eq!(fmt_pace(345.0), "5'45\"");
        assert_eq!(fmt_pace(0.0), "--");
    }

    #[test]
    fn smooth_track_hits_target_pace_and_stays_inside() {
        let fence = rect_fence();
        let r = generate(&fence, &[], 345.0, 2000.0, 0.6, 12345, 20.0, false).unwrap();

        // 距离落在目标附近（±3%）
        let d = distance_of(&r.points);
        assert!(
            (d - 2000.0).abs() / 2000.0 < 0.03,
            "距离偏差过大: {} m",
            d
        );

        // 实测配速落在允许窗口
        assert!(
            r.in_window(),
            "配速 {} 不在窗口 {:?}..{:?}",
            r.pace_sec_km,
            r.window_lo,
            r.window_hi
        );

        // 100% 落在围栏内
        assert_all_inside(&r.points, &fence);

        // 每秒一个点
        assert_eq!(r.points.len(), 690, "2km @5'45 应为 690 点");
        assert!(r
            .points
            .iter()
            .enumerate()
            .all(|(i, p)| p.sec_offset == i as i32));
    }

    #[test]
    fn burr_track_hits_target_pace_and_stays_inside() {
        let fence = rect_fence();
        let r = generate(&fence, &[], 345.0, 2000.0, 0.6, 999, 20.0, true).unwrap();

        assert!(r.in_window(), "配速 {} 超窗", r.pace_sec_km);
        assert_all_inside(&r.points, &fence);
        let d = distance_of(&r.points);
        assert!((d - 2000.0).abs() / 2000.0 < 0.03, "距离偏差过大: {}", d);
    }

    #[test]
    fn avoids_banned_area() {
        let fence = rect_fence();
        // 把禁跑区放在几何中心，覆盖 ±30% 范围
        let (clat, clon) = geo::centroid(&fence);
        let d = 0.00016;
        let ban = vec![
            (clat - d, clon - d),
            (clat - d, clon + d),
            (clat + d, clon + d),
            (clat + d, clon - d),
        ];
        let r = generate(&fence, std::slice::from_ref(&ban), 345.0, 1000.0, 0.4, 7, 20.0, true).unwrap();

        let banned = r
            .points
            .iter()
            .filter(|p| geo::point_in_poly(p.lat, p.lon, &ban))
            .count();
        assert_eq!(banned, 0, "有 {} 个点落进禁跑区", banned);
    }

    #[test]
    fn same_seed_is_deterministic() {
        let fence = rect_fence();
        let a = generate(&fence, &[], 345.0, 1000.0, 0.6, 42, 20.0, true).unwrap();
        let b = generate(&fence, &[], 345.0, 1000.0, 0.6, 42, 20.0, true).unwrap();
        assert_eq!(a.points.len(), b.points.len());
        for (x, y) in a.points.iter().zip(b.points.iter()) {
            assert_eq!(x.lat, y.lat);
            assert_eq!(x.lon, y.lon);
        }
    }

    #[test]
    fn different_seed_changes_shape() {
        let fence = rect_fence();
        let a = generate(&fence, &[], 345.0, 1000.0, 0.6, 1, 20.0, true).unwrap();
        let b = generate(&fence, &[], 345.0, 1000.0, 0.6, 2, 20.0, true).unwrap();
        let diff = a
            .points
            .iter()
            .zip(b.points.iter())
            .any(|(x, y)| x.lat != y.lat || x.lon != y.lon);
        assert!(diff, "不同种子应生成不同轨迹");
    }

    #[test]
    fn rejects_degenerate_input() {
        assert!(generate(&[], &[], 345.0, 2000.0, 0.6, 1, 20.0, false).is_err());
        let fence = rect_fence();
        assert!(generate(&fence, &[], 0.0, 2000.0, 0.6, 1, 20.0, false).is_err());
    }

    #[test]
    fn generated_tracks_pass_realism_audit() {
        let fence = rect_fence();
        for seed in [1_i64, 2, 3, 42, 999] {
            let r = generate(&fence, &[], 345.0, 2000.0, 0.6, seed, 20.0, true).unwrap();
            let a = realism(&r.points);
            let mut mi = 0usize;
            let mut md = 0.0f64;
            for (i, w) in r.points.windows(2).enumerate() {
                let d = geo::hav(w[0].lat, w[0].lon, w[1].lat, w[1].lon);
                if d > md {
                    md = d;
                    mi = i;
                }
            }
            println!(
                "seed={seed} max_speed={:.2} (i={mi}, d={:.2}) max_accel={:.2} stationary={:.1}%",
                a.max_speed_mps,
                md,
                a.max_accel_mps2,
                a.stationary_ratio * 100.0
            );
            assert!(realism_ok(&a), "seed={seed} 体检未过：{:?}", a);
        }
    }

    #[test]
    fn best_generator_returns_a_track() {
        let fence = rect_fence();
        let r = generate_best(&fence, &[], 345.0, 2000.0, 0.6, 0, 20.0, true).unwrap();
        assert!(realism_ok(&realism(&r.points)));
        assert!(r.in_window());
    }

    #[test]
    fn different_seeds_start_at_different_points() {
        let fence = rect_fence();
        let a = generate(&fence, &[], 345.0, 2000.0, 0.6, 11, 20.0, true).unwrap();
        let b = generate(&fence, &[], 345.0, 2000.0, 0.6, 12, 20.0, true).unwrap();
        let d = geo::hav(
            a.points[0].lat,
            a.points[0].lon,
            b.points[0].lat,
            b.points[0].lon,
        );
        assert!(d > 3.0, "相邻种子起跑点只差 {:.1}m", d);
    }

    #[test]
    fn window_pace_range_is_finite() {
        let fence = rect_fence();
        let r = generate(&fence, &[], 345.0, 1000.0, 0.6, 5, 20.0, true).unwrap();
        let (fast, slow) = window_pace_range(&r.points, 15);
        assert!(fast > 0.0 && slow > 0.0);
        assert!(fast <= slow);
    }

    // ------------------------------------------------------------ 跑道精度

    #[test]
    fn official_400m_fence_rebuilds_official_geometry() {
        let fence = official_track_fence();
        let ctx = Fence::new(&fence, &[]);
        let st = lane::fit(&ctx);
        assert_eq!(st.lanes, 8, "标准 400 m 场地应该能分出 8 道");
        assert!(
            (st.straight - 84.39).abs() < 0.3,
            "直道反解成 {:.2} m",
            st.straight
        );
        assert!(
            (st.kerb_r - 36.5).abs() < 0.25,
            "内突沿反解成 {:.2} m",
            st.kerb_r
        );
    }

    #[test]
    fn emitted_track_stays_in_the_chosen_lane() {
        let fence = official_track_fence();
        let ctx = Fence::new(&fence, &[]);
        let st = lane::fit(&ctx);
        let r = generate(&fence, &[], 345.0, 2000.0, 0.6, 2024, 20.0, true).unwrap();

        let width = st.lanes as f64 * lane::LANE_WIDTH_M;
        let mut on_centre = 0usize;
        for p in &r.points {
            let off = st.lateral_offset(p.lat, p.lon);
            assert!(
                off > -0.6 && off < width + 0.6,
                "点横向偏移 {:.2} m 跑出了跑道带 [0, {:.2}]",
                off,
                width
            );
            if st.nearest_part(off).1 <= LANE_LOCK_TOLERANCE_M {
                on_centre += 1;
            }
        }
        let share = on_centre as f64 / r.points.len() as f64;
        println!(
            "子道贴线率 {:.1}% · {}",
            share * 100.0,
            r.summary.brief()
        );
        assert!(share > 0.90, "只有 {:.1}% 的点贴在子道中线上", share * 100.0);
        assert!(r.summary.on_lane_ratio > 0.90);
    }

    #[test]
    fn runs_produce_lane_switches_and_pace_events() {
        let fence = rect_fence();
        let mut switched = 0;
        let mut events = 0;
        for seed in [3_i64, 8, 17, 42, 91, 256] {
            let r = generate(&fence, &[], 345.0, 2000.0, 0.6, seed, 20.0, true).unwrap();
            let s = &r.summary;
            if s.lane_changes + s.dodges > 0 {
                switched += 1;
            }
            if s.accels + s.decels + s.pauses > 0 {
                events += 1;
            }
            println!("seed={seed:>3} · {}", s.brief());
        }
        assert!(switched >= 5, "6 个种子里只有 {switched} 个换了道");
        assert_eq!(events, 6, "配速事件没有稳定出现");
    }

    #[test]
    fn speed_distribution_looks_like_a_runner() {
        let fence = official_track_fence();
        let target = 1000.0 / 345.0;
        let mut all: Vec<f64> = Vec::new();
        for seed in [1_i64, 5, 77] {
            let r = generate(&fence, &[], 345.0, 2000.0, 0.6, seed, 20.0, true).unwrap();
            for w in r.points.windows(2) {
                all.push(geo::hav(w[0].lat, w[0].lon, w[1].lat, w[1].lon));
            }
        }
        all.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let q = |p: f64| all[((all.len() - 1) as f64 * p) as usize];
        println!(
            "速度分布 p5={:.2} p50={:.2} p90={:.2} p99={:.2} · 目标 {:.2} m/s",
            q(0.05),
            q(0.50),
            q(0.90),
            q(0.99),
            target
        );
        assert!(
            (q(0.50) - target).abs() < 0.4,
            "中位速度 {:.2} 偏离目标 {:.2}",
            q(0.50),
            target
        );
        assert!(q(0.99) < target * 1.8, "99 分位速度 {:.2} 太快", q(0.99));
        assert!(q(0.05) < target * 0.8, "最慢的 5% 没有慢下来");
    }

    #[test]
    fn survives_awkward_places_and_settings() {
        let official = official_track_fence();
        let rect = rect_fence();
        let (clat, clon) = geo::centroid(&rect);
        // 又窄又长的场地：只放得下 1~2 道
        let narrow = vec![
            (clat - 0.00030, clon - 0.00006),
            (clat - 0.00030, clon + 0.00006),
            (clat + 0.00030, clon + 0.00006),
            (clat + 0.00030, clon - 0.00006),
        ];
        // 横穿跑道中段的禁跑区
        let ban = vec![
            (clat - 0.00010, clon - 0.00040),
            (clat - 0.00010, clon + 0.00040),
            (clat + 0.00010, clon + 0.00040),
            (clat + 0.00010, clon - 0.00040),
        ];

        let places: [(&str, &Poly, bool); 3] = [
            ("official", &official, false),
            ("rect", &rect, true),
            ("narrow", &narrow, false),
        ];
        for (place, fence, with_ban) in places {
            let bans: Vec<Poly> = if with_ban { vec![ban.clone()] } else { Vec::new() };
            for (km, pace, noise, burrs) in [
                (0.4_f64, 240.0_f64, 0.0_f64, false),
                (1.0, 480.0, 0.6, true),
                (5.0, 345.0, 1.6, true),
            ] {
                for seed in 0..3i64 {
                    let r = generate(fence, &bans, pace, km * 1000.0, noise, seed, 20.0, burrs)
                        .unwrap_or_else(|e| panic!("公里 {km} 配速 {pace} 生成失败：{e}"));
                    let d = distance_of(&r.points);
                    assert!(
                        (d - km * 1000.0).abs() / (km * 1000.0) < 0.03,
                        "距离 {d:.0} 偏离 {:.0}",
                        km * 1000.0
                    );
                    assert_all_inside(&r.points, fence);
                    assert!(r.in_window());
                    let banned = r
                        .points
                        .iter()
                        .filter(|p| bans.iter().any(|b| geo::point_in_poly(p.lat, p.lon, b)))
                        .count();
                    assert_eq!(banned, 0, "禁跑区里有 {banned} 个点");
                    let rm = realism(&r.points);
                    assert!(
                        realism_ok(&rm),
                        "{place} 公里 {km} 配速 {pace} noise {noise}：{rm:?}"
                    );
                    let s = &r.summary;
                    assert!((1..=s.lanes).contains(&s.lane_start));
                    assert!((1..=s.lanes).contains(&s.lane_end));
                }
            }
        }
    }

    /// 短距离 + 停顿 + 快配速曾把配速标定逼到「速度尺度被无限放大、点位被
    /// 位移兜底拽进内场」的假轨道。速度上限 + 位移兜底拆分后必须仍贴在道上。
    #[test]
    fn short_fast_runs_stay_on_the_track() {
        let rect = rect_fence();
        let (clat, clon) = geo::centroid(&rect);
        let ban = vec![
            (clat - 0.00010, clon - 0.00040),
            (clat - 0.00010, clon + 0.00040),
            (clat + 0.00010, clon + 0.00040),
            (clat + 0.00010, clon - 0.00040),
        ];
        let bans = vec![ban];
        let ctx = Fence::new(&rect, &bans);
        let st = lane::fit(&ctx);
        let width = st.lanes as f64 * lane::LANE_WIDTH_M;
        for seed in 0..6 {
            let r = generate(&rect, &bans, 240.0, 400.0, 0.0, seed, 20.0, false).unwrap();
            for p in &r.points {
                let off = st.lateral_offset(p.lat, p.lon);
                assert!(
                    off > -0.2 && off < width + 0.2,
                    "seed={seed} 有点跑离跑道：横向偏移 {off:.2} m"
                );
            }
            assert!(
                realism_ok(&realism(&r.points)),
                "seed={seed} 体检未过：{:?}",
                realism(&r.points)
            );
            assert!(r.in_window(), "seed={seed} 配速超窗");
        }
    }

    #[test]
    fn real_venues_get_standard_400m_lanes() {
        for (name, fence, bans) in real_venues() {
            let ctx = Fence::new(&fence, &bans);
            let st = lane::fit(&ctx);
            let usable = st.usable.iter().filter(|b| **b).count();
            println!(
                "{name}: lanes={} usable={} straight={:.2} kerb={:.2} center=({:.6},{:.6})",
                st.lanes, usable, st.straight, st.kerb_r, st.center.0, st.center.1
            );
            assert_eq!(st.lanes, 8, "{name} 应该重建出 8 条标准跑道");
            assert!(
                (st.straight - lane::STANDARD_STRAIGHT_M).abs() < 1e-9,
                "{name} 直道被缩放了：{:.2}",
                st.straight
            );
            assert!(
                (st.kerb_r - lane::STANDARD_KERB_R_M).abs() < 1e-9,
                "{name} 内突沿被缩放了：{:.2}",
                st.kerb_r
            );
            assert_eq!(usable, 8, "{name} 有 {} 条道不可用", 8 - usable);

            for seed in [7_i64, 42] {
                let r = generate(&fence, &bans, 345.0, 2000.0, 0.6, seed, 20.0, true).unwrap();
                assert_all_inside(&r.points, &fence);
                let banned = r
                    .points
                    .iter()
                    .filter(|p| bans.iter().any(|b| geo::point_in_poly(p.lat, p.lon, b)))
                    .count();
                assert_eq!(banned, 0, "{name} seed={seed} 有点跑进禁跑区");
                assert!(r.in_window());

                // 轨迹点必须贴着标准跑道的 1/5 子道中线（不是被放大后的「假跑道」）
                let mut on_centre = 0usize;
                for p in &r.points {
                    let off = st.lateral_offset(p.lat, p.lon);
                    if st.nearest_part(off).1 <= LANE_LOCK_TOLERANCE_M {
                        on_centre += 1;
                    }
                }
                let share = on_centre as f64 / r.points.len() as f64;
                println!(
                    "   {name} seed={seed} 贴线率 {:.1}% · {}",
                    share * 100.0,
                    r.summary.brief()
                );
                assert!(
                    share > 0.90,
                    "{name} seed={seed} 贴线率只有 {:.1}%",
                    share * 100.0
                );
                assert!(
                    r.summary.on_lane_ratio >= 0.95,
                    "{name} seed={seed} 贴线率只有 {:.1}%",
                    r.summary.on_lane_ratio * 100.0
                );
            }
        }
    }

    #[test]
    fn lane_holds_are_strictly_on_sub_lane_centres() {
        for (name, fence, bans) in real_venues() {
            let ctx = Fence::new(&fence, &bans);
            let st = lane::fit(&ctx);
            for seed in [7_i64, 42, 20241221] {
                let r = generate(&fence, &bans, 345.0, 2000.0, 0.6, seed, 20.0, true).unwrap();
                let n = r.points.len();
                let plan = events::plan(n, &st, seed);
                let mut hold = 0usize;
                let mut max_delta = 0.0f64;
                let mut max_hold_dev = 0.0f64;
                for (i, p) in r.points.iter().enumerate() {
                    let off = st.lateral_offset(p.lat, p.lon);
                    let pd = plan.d[i];
                    let delta = (off - pd).abs();
                    max_delta = max_delta.max(delta);
                    assert!(
                        delta <= 0.06,
                        "{name} seed={seed} 第 {i} 点横向 {off:.3} m 偏离计划 {pd:.3} m"
                    );
                    let plan_dev = (0..st.lanes * lane::PARTS_PER_LANE)
                        .map(|k| (pd - Stadium::part_center(k)).abs())
                        .fold(f64::MAX, f64::min);
                    if plan_dev < 1e-6 {
                        // 不换道的时间点：计划位置就是某个 1/5 子道的中线
                        hold += 1;
                        let dev = (0..st.lanes * lane::PARTS_PER_LANE)
                            .map(|k| (off - Stadium::part_center(k)).abs())
                            .fold(f64::MAX, f64::min);
                        max_hold_dev = max_hold_dev.max(dev);
                    }
                }
                let hold_share = hold as f64 / n as f64;
                println!(
                    "{name} seed={seed}: 贴线 {:.1}% · 子道中线上 {:.1}% · 最大横向偏差 {:.3} m",
                    r.summary.on_lane_ratio * 100.0,
                    hold_share * 100.0,
                    max_delta
                );
                assert!(
                    hold_share > 0.90,
                    "{name} seed={seed} 只有 {:.1}% 的时间点在子道中线上",
                    hold_share * 100.0
                );
                assert!(
                    max_hold_dev <= 0.06,
                    "{name} seed={seed} 子道中线上的点最大偏差 {max_hold_dev:.3} m"
                );
                assert!(
                    max_delta <= 0.06,
                    "{name} seed={seed} 实际横向位置偏离计划 {max_delta:.3} m"
                );
                assert!(
                    r.summary.on_lane_ratio >= 0.95,
                    "{name} seed={seed} 贴线率只有 {:.1}%",
                    r.summary.on_lane_ratio * 100.0
                );
            }
        }
    }

    #[test]
    fn summary_reports_lane_range() {
        let fence = rect_fence();
        let r = generate(&fence, &[], 345.0, 2000.0, 0.6, 5, 20.0, true).unwrap();
        let s = &r.summary;
        assert!((1..=s.lanes).contains(&s.lane_start));
        assert!((1..=s.lanes).contains(&s.lane_end));
        assert_eq!(s.parts_per_lane, lane::PARTS_PER_LANE);
        assert!((1..=s.parts_per_lane).contains(&s.lane_part_start));
        assert!((1..=s.parts_per_lane).contains(&s.lane_part_end));
        assert!(s.straight_m >= 0.0 && s.kerb_r_m > 0.0);
        assert!(s.brief().starts_with("第 "));
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    fn rect_fence() -> Poly {
        let (clat, clon) = (29.5330, 106.6050);
        let (dlat, dlon) = (0.00052, 0.00052);
        vec![
            (clat - dlat, clon - dlon),
            (clat - dlat, clon + dlon),
            (clat + dlat, clon + dlon),
            (clat + dlat, clon - dlon),
        ]
    }

    /// 到局部弦的垂距 / 弦长。
    ///
    /// 这是「尖刺」的物理定义：正常跑动里，中间点应该贴着前后两点的连线
    /// （比值很小）；出峰又原路返回的针状突起，比值会接近甚至超过 1。
    /// 只用「航向变化」不行 —— 暂停时相邻点几乎重合，方位角是噪声。
    fn spur_ratio(pts: &[TrackPoint], i: usize) -> Option<f64> {
        let a = (pts[i - 1].lat, pts[i - 1].lon);
        let b = (pts[i].lat, pts[i].lon);
        let c = (pts[i + 1].lat, pts[i + 1].lon);

        let chord = geo::hav(a.0, a.1, c.0, c.1);
        if chord < 1.5 {
            return None; // 几乎静止，没有判别意义
        }
        // 平面近似下的点到直线距离
        let scale = (a.0.to_radians().cos()).max(0.2);
        let ax = a.1 * scale;
        let ay = a.0;
        let bx = b.1 * scale;
        let by = b.0;
        let cx = c.1 * scale;
        let cy = c.0;
        let dx = cx - ax;
        let dy = cy - ay;
        let len = (dx * dx + dy * dy).sqrt();
        if len <= 0.0 {
            return None;
        }
        let cross = ((bx - ax) * dy - (by - ay) * dx).abs() / len;
        // 把「度」换算成米量级比例（同一尺度下相除，单位约掉）
        Some(cross / (chord / 111_320.0))
    }

    fn worst_spur(pts: &[TrackPoint]) -> (usize, f64) {
        let mut worst = (0usize, 0.0f64);
        for i in 1..pts.len().saturating_sub(1) {
            if let Some(r) = spur_ratio(pts, i) {
                if r > worst.1 {
                    worst = (i, r);
                }
            }
        }
        worst
    }

    #[test]
    fn burrs_have_no_needle_spikes() {
        let fence = rect_fence();
        for seed in [0_i64, 7, 42, 555, 20240101] {
            let r = generate(&fence, &[], 345.0, 2000.0, 0.6, seed, 20.0, true).unwrap();
            let (idx, ratio) = worst_spur(&r.points);
            let g = r
                .points
                .windows(2)
                .map(|w| geo::hav(w[0].lat, w[0].lon, w[1].lat, w[1].lon))
                .fold(0.0f64, f64::max);
            println!(
                "seed={seed:>9}  最尖点 #{idx}  垂距/弦长 = {ratio:.2}  最大间距 {g:.2} m"
            );
            assert!(
                ratio < 0.9,
                "seed={seed} 第 {idx} 点出现针状突起（{ratio:.2}）"
            );
        }
    }
}
