//! 随机事件时间线：跑道切换、避让、加速、减速、停顿。
//!
//! 轨迹不是「在椭圆上撒噪声」，而是一次 1 Hz 的仿真：
//!
//!  * **横向** —— 每条跑道横向再细分 5 段（1/5 道宽）。跑者锁在某一个
//!    子道中线上；变道幅度随机为 1/5、2/5、3/5、4/5、5/5 道宽，且分
//!    **慢速变道**（4~7 秒）与**快速变道**（2~3 秒）两种节奏；
//!    避让是「换出去 → 跑一段 → 换回原子道」；
//!  * **纵向** —— 配速由事件驱动（加速 / 减速 / 停顿），
//!    再经过一道**加速度限幅**，所以速度曲线不会有一秒内突变的台阶。
//!
//! 两个维度都只产生「时间线」，几何交给 `lane` 模块按 (弧长, 横向距离) 采样。

use super::lane::{Stadium, LANE_WIDTH_M, PARTS_PER_LANE};
use crate::rng::Rng;
use std::f64::consts::{PI, TAU};

/// 正常跑步的加速度上限（m/s²）。
pub const ACCEL_MAX_MPS2: f64 = 0.55;

/// 减速比加速更容易，取稍大一点（m/s²）。
pub const DECEL_MAX_MPS2: f64 = 0.80;

/// 目标速度上限（m/s）。略低于单秒位移硬上限 6 m，给换道横向速度留余量；
/// 也保证配速标定时「距离随速度尺度」是单调的，不会出现速度尺度被无限放大。
pub const MAX_SPEED_MPS: f64 = 5.9;

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct EventStats {
    /// 变道次数（不含避让的两条腿）
    pub lane_changes: usize,
    /// 避让 / 超越（出去再回来）次数
    pub dodges: usize,
    /// 加速段次数
    pub accels: usize,
    /// 减速段次数
    pub decels: usize,
    /// 完全停下来的次数
    pub pauses: usize,
}

/// 一次横向移动：从全局子道 `from` 到 `to`，耗时 `dur` 秒。
#[derive(Clone, Copy, Debug)]
pub struct MoveEvent {
    pub from: usize,
    pub to: usize,
    pub dur: usize,
    pub fast: bool,
}

/// 一次跑步的横向与纵向计划。
pub struct Plan {
    /// 逐秒的横向位置（相对内突沿的米数，落在子道中线上）。
    pub d: Vec<f64>,
    /// 逐秒配速乘数（均值约 1）。
    pub mult: Vec<f64>,
    /// 横向移动明细：1/5~5/5 变道与慢/快节奏。
    pub move_events: Vec<MoveEvent>,
    pub lane_start: usize,
    pub lane_end: usize,
    /// 起始 / 结束子道在所在道内的序号（1..=5）。
    pub part_start: usize,
    pub part_end: usize,
    pub stats: EventStats,
}

/// 横向动作。先按时间排成动作序列，再一次性摊平到逐秒数组。
enum Act {
    Hold { part: usize, dur: usize },
    Move { from: usize, to: usize, dur: usize },
}

/// 横向计划的中间结果。
struct LateralPlan {
    d: Vec<f64>,
    moves: Vec<usize>,
    move_events: Vec<MoveEvent>,
    lane_start: usize,
    lane_end: usize,
    part_start: usize,
    part_end: usize,
    stats: EventStats,
}

/// 生成整条跑步的横向 + 纵向计划。
pub fn plan(n: usize, st: &Stadium, seed: i64) -> Plan {
    let lat = lane_timeline(n, st, seed);
    let (mult, speed_stats) = speed_timeline(n, seed, &lat.moves);
    let stats = EventStats {
        lane_changes: lat.stats.lane_changes,
        dodges: lat.stats.dodges,
        ..speed_stats
    };
    Plan {
        d: lat.d,
        mult,
        move_events: lat.move_events,
        lane_start: lat.lane_start,
        lane_end: lat.lane_end,
        part_start: lat.part_start,
        part_end: lat.part_end,
        stats,
    }
}

// ------------------------------------------------------------------ 横向

fn lane_timeline(n: usize, st: &Stadium, seed: i64) -> LateralPlan {
    let mut rnd = Rng::new(seed.wrapping_mul(1_000_003).wrapping_add(505));
    let mut usable_lanes: Vec<usize> = (1..=st.lanes)
        .filter(|k| st.usable.get(k - 1).copied().unwrap_or(true))
        .collect();
    if usable_lanes.is_empty() {
        usable_lanes = vec![st.lanes.max(1)];
    }

    // 起始：随机道 + 随机 1/5 子道
    let start_lane = usable_lanes[rnd.below(usable_lanes.len() as i32) as usize];
    let start_part_in_lane = 1 + rnd.below(PARTS_PER_LANE as i32) as usize;
    let mut cur_part =
        (start_lane - 1) * PARTS_PER_LANE + (start_part_in_lane - 1);

    let mut acts: Vec<Act> = Vec::new();
    let mut moves: Vec<usize> = Vec::new();
    let mut move_events: Vec<MoveEvent> = Vec::new();
    let mut stats = EventStats::default();
    let mut used = 0usize;

    // 起跑：先在起始子道跑一段，再开始有动作。
    let warm = rnd.range(15, 45) as usize;
    acts.push(Act::Hold {
        part: cur_part,
        dur: warm,
    });
    used += warm;

    while used + 14 < n {
        let roll = rnd.next_f64();

        if roll < 0.55 {
            // 单次变道：1/5 ~ 5/5 道宽，慢速或快速。
            if let Some(target) = choose_target(cur_part, st, &usable_lanes, &mut rnd) {
                let (dur, fast) = choose_move_speed(&mut rnd);
                acts.push(Act::Move {
                    from: cur_part,
                    to: target,
                    dur,
                });
                move_events.push(MoveEvent {
                    from: cur_part,
                    to: target,
                    dur,
                    fast,
                });
                moves.push(used);
                stats.lane_changes += 1;
                cur_part = target;
                used += dur;

                let hold = rnd.range(30, 80) as usize;
                acts.push(Act::Hold {
                    part: cur_part,
                    dur: hold,
                });
                used += hold;
                continue;
            }
        } else if roll < 0.80 {
            // 避让 / 超越：换出去跑一段，再换回原子道；两条腿各自慢/快。
            if let Some(target) = choose_target(cur_part, st, &usable_lanes, &mut rnd) {
                let back = cur_part;
                let (dur, fast) = choose_move_speed(&mut rnd);
                acts.push(Act::Move {
                    from: cur_part,
                    to: target,
                    dur,
                });
                move_events.push(MoveEvent {
                    from: cur_part,
                    to: target,
                    dur,
                    fast,
                });
                moves.push(used);
                used += dur;

                let hold = rnd.range(12, 38) as usize;
                acts.push(Act::Hold {
                    part: target,
                    dur: hold,
                });
                used += hold;

                let (dur2, fast2) = choose_move_speed(&mut rnd);
                acts.push(Act::Move {
                    from: target,
                    to: back,
                    dur: dur2,
                });
                move_events.push(MoveEvent {
                    from: target,
                    to: back,
                    dur: dur2,
                    fast: fast2,
                });
                moves.push(used);
                used += dur2;
                stats.dodges += 1;
                cur_part = back;

                let hold2 = rnd.range(24, 60) as usize;
                acts.push(Act::Hold {
                    part: cur_part,
                    dur: hold2,
                });
                used += hold2;
                continue;
            }
        }

        // 这一段就守在当前子道。
        let hold = rnd.range(28, 70) as usize;
        acts.push(Act::Hold {
            part: cur_part,
            dur: hold,
        });
        used += hold;
    }

    // 摊平到逐秒：Hold 落在子道中线，Move 用半周期余弦 S 形（两端横向速度为 0）。
    let mut d = vec![Stadium::part_center(cur_part); n];
    let mut idx = 0usize;
    for act in &acts {
        if idx >= n {
            break;
        }
        match *act {
            Act::Hold { part, dur } => {
                let v = Stadium::part_center(part);
                for _ in 0..dur {
                    if idx >= n {
                        break;
                    }
                    d[idx] = v;
                    idx += 1;
                }
            }
            Act::Move { from, to, dur } => {
                let from_d = Stadium::part_center(from);
                let to_d = Stadium::part_center(to);
                let dur = dur.max(1);
                for k in 0..dur {
                    if idx >= n {
                        break;
                    }
                    let u = (k + 1) as f64 / dur as f64;
                    let s = 0.5 - 0.5 * (PI * u).cos();
                    d[idx] = from_d + (to_d - from_d) * s;
                    idx += 1;
                }
            }
        }
    }
    if idx > 0 {
        let last = d[idx - 1];
        while idx < n {
            d[idx] = last;
            idx += 1;
        }
    }

    let hi = (st.lanes.max(1) as f64) * LANE_WIDTH_M - 0.05;
    for v in d.iter_mut() {
        *v = v.clamp(0.05, hi);
    }

    // 结束子道按最后一个点的实际横向位置取最近子道，
    // 避免「最后一次变道被截断」时摘要写的还是目标子道。
    let (end_part, _) = st.nearest_part(d[n - 1]);
    let lane_end = Stadium::part_lane(end_part).min(st.lanes.max(1));
    let part_end = Stadium::part_in_lane(end_part);

    LateralPlan {
        d,
        moves,
        move_events,
        lane_start: start_lane,
        lane_end,
        part_start: start_part_in_lane,
        part_end,
        stats,
    }
}

/// 慢速变道 4~7 秒，快速变道 2~3 秒；快速约占 40%。
fn choose_move_speed(rnd: &mut Rng) -> (usize, bool) {
    let fast = rnd.next_f64() < 0.40;
    let dur = if fast {
        rnd.range(2, 4) as usize
    } else {
        rnd.range(4, 8) as usize
    };
    (dur, fast)
}

/// 在当前子道的 1/5 ~ 5/5 道宽范围内随机挑一个目标子道。
///
/// 只落在可用道内；向外侧（道号更大）的方向权重略高，因为超越比让路常见。
fn choose_target(
    current: usize,
    st: &Stadium,
    usable_lanes: &[usize],
    rnd: &mut Rng,
) -> Option<usize> {
    let total = st.lanes.max(1) * PARTS_PER_LANE;
    let mut candidates: Vec<(usize, f64)> = Vec::new();
    for delta in 1..=PARTS_PER_LANE {
        for dir in [-1i32, 1i32] {
            let t = current as i32 + dir * delta as i32;
            if t < 0 || t >= total as i32 {
                continue;
            }
            let t = t as usize;
            let lane = Stadium::part_lane(t);
            if !usable_lanes.contains(&lane) {
                continue;
            }
            let w = if dir > 0 { 0.62 } else { 0.38 };
            candidates.push((t, w));
        }
    }
    if candidates.is_empty() {
        return None;
    }
    let sum: f64 = candidates.iter().map(|(_, w)| *w).sum();
    let mut pick = rnd.next_f64() * sum;
    let mut chosen = candidates[0].0;
    for &(t, w) in &candidates {
        pick -= w;
        if pick <= 0.0 {
            chosen = t;
            break;
        }
    }
    Some(chosen)
}

// ------------------------------------------------------------------ 纵向

/// 配速时间线：基准起伏 + 起跑/收尾 + 加速/减速/停顿事件，最后限幅。
fn speed_timeline(n: usize, seed: i64, moves: &[usize]) -> (Vec<f64>, EventStats) {
    let mut rnd = Rng::new(seed.wrapping_mul(7_919).wrapping_add(2_027));
    let mut m = vec![1.0f64; n];
    let mut stats = EventStats::default();

    // 长周期起伏：整场 2~4 个周期的轻微快慢。
    let cycles = 2.0 + rnd.below(3) as f64;
    let amp = rnd.uniform(0.012, 0.040);
    let phase = rnd.uniform(0.0, TAU);
    for (k, v) in m.iter_mut().enumerate() {
        let u = k as f64 / n.max(1) as f64;
        *v *= 1.0 + amp * (TAU * cycles * u + phase).sin();
    }

    // 疲劳（后半程变慢）或负分割（后半程更快）。
    let drift = if rnd.boolean() {
        rnd.uniform(0.01, 0.05)
    } else {
        -rnd.uniform(0.0, 0.03)
    };
    for (k, v) in m.iter_mut().enumerate() {
        let u = k as f64 / n.max(1) as f64;
        *v *= 1.0 - drift * u;
    }

    // 起跑：10~25 秒从走/慢跑提上来。
    let warm = (10 + rnd.below(16) as usize).clamp(1, (n / 3).max(1));
    for (k, v) in m.iter_mut().take(warm).enumerate() {
        let u = k as f64 / warm as f64;
        *v *= 0.72 + 0.28 * u;
    }

    // 收尾：一半概率冲刺，一半概率冷身。
    let cool = (8 + rnd.below(11) as usize).clamp(1, (n / 3).max(1));
    let fast_finish = rnd.boolean();
    let tail = if fast_finish {
        1.04 + rnd.next_f64() * 0.07
    } else {
        0.84 + rnd.next_f64() * 0.10
    };
    let tail_start = n.saturating_sub(cool);
    for (k, v) in m.iter_mut().enumerate().skip(tail_start) {
        let u = (k - tail_start) as f64 / cool as f64;
        *v *= 1.0 + (tail - 1.0) * u;
    }

    // 事件区：起跑段与收尾段之间切槽，一槽一个事件，互不打架。
    let lo = warm;
    let hi = n.saturating_sub(cool);
    let span = hi.saturating_sub(lo);
    let slots = (span / 55).max(1);
    if span > 30 {
        for s in 0..slots {
            let slot_lo = lo + span * s / slots;
            let slot_hi = lo + span * (s + 1) / slots;
            let room = slot_hi.saturating_sub(slot_lo + 22);
            if room < 4 {
                continue;
            }
            let at = slot_lo + rnd.below(room as i32) as usize;
            match rnd.below(100) {
                0..=44 => {
                    // 加速：像追人 / 快跑一段
                    let delta = rnd.uniform(0.07, 0.18);
                    let ramp = rnd.range(3, 8) as usize;
                    let hold = rnd.range(8, 31) as usize;
                    plateau(&mut m, at, ramp, hold, delta);
                    stats.accels += 1;
                }
                45..=79 => {
                    // 减速：喘口气 / 让人
                    let delta = -rnd.uniform(0.10, 0.30);
                    let ramp = rnd.range(3, 8) as usize;
                    let hold = rnd.range(6, 19) as usize;
                    plateau(&mut m, at, ramp, hold, delta);
                    stats.decels += 1;
                }
                _ => {
                    // 停顿：系鞋带 / 等人，速度直接压到 0，由限幅器慢慢刹停
                    let ramp = rnd.range(3, 6) as usize;
                    let hold = rnd.range(6, 15) as usize;
                    plateau(&mut m, at, ramp, hold, -1.0);
                    stats.pauses += 1;
                }
            }
        }
    }

    // 换道常伴随一次加速（超越），让两个维度在同一段时间上对齐。
    for &at in moves {
        if rnd.next_f64() < 0.55 {
            let start = at.saturating_sub(rnd.range(1, 5) as usize);
            let ramp = rnd.range(3, 7) as usize;
            let hold = rnd.range(6, 21) as usize;
            plateau(&mut m, start, ramp, hold, rnd.uniform(0.05, 0.14));
            stats.accels += 1;
        }
    }

    // 每秒的细小抖动：AR(1)，看起来像呼吸/步频变化，不像台阶。
    let mut jitter = 0.0;
    for v in m.iter_mut() {
        jitter = 0.65 * jitter + rnd.uniform(-1.0, 1.0) * 0.011;
        *v = (*v * (1.0 + jitter)).clamp(0.0, 1.7);
    }

    // 均值归一到 1：外层再做一次二分找总距离，这里只决定形状。
    let mean = m.iter().sum::<f64>() / n.max(1) as f64;
    if mean > 0.0 {
        for v in m.iter_mut() {
            *v /= mean;
        }
    }

    (m, stats)
}

/// 在 `at` 处叠一个「斜坡上升 → 保持 → 斜坡回落」的平台，两端连续。
fn plateau(m: &mut [f64], at: usize, ramp: usize, hold: usize, delta: f64) {
    let n = m.len();
    let ramp = ramp.max(1);
    for k in 0..ramp {
        let idx = at + k;
        if idx >= n {
            return;
        }
        let w = 0.5 - 0.5 * (PI * k as f64 / ramp as f64).cos();
        m[idx] *= 1.0 + delta * w;
    }
    for k in 0..hold {
        let idx = at + ramp + k;
        if idx >= n {
            return;
        }
        m[idx] *= 1.0 + delta;
    }
    for k in 0..=ramp {
        let idx = at + ramp + hold + k;
        if idx >= n {
            return;
        }
        let w = 0.5 + 0.5 * (PI * k as f64 / ramp as f64).cos();
        m[idx] *= 1.0 + delta * w;
    }
}

/// 把目标速度按加速度上限限幅，得到物理上跑得出来的速度曲线。
pub fn rate_limit(target: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(target.len());
    let mut prev = 0.0f64;
    for (i, &raw) in target.iter().enumerate() {
        let t = raw.clamp(0.0, MAX_SPEED_MPS);
        let v = if i == 0 {
            t
        } else {
            let dv = (t - prev).clamp(-DECEL_MAX_MPS2, ACCEL_MAX_MPS2);
            (prev + dv).max(0.0)
        };
        out.push(v);
        prev = v;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stadium() -> Stadium {
        Stadium {
            center: (29.5330, 106.6050),
            theta_y: 0.0,
            straight: 84.39,
            kerb_r: 36.5,
            lanes: 8,
            usable: vec![true; 8],
        }
    }

    #[test]
    fn lane_plan_stays_inside_the_painted_band() {
        let st = stadium();
        let p = plan(690, &st, 3);
        let hi = 8.0 * LANE_WIDTH_M + 1e-9;
        for &d in &p.d {
            assert!(d >= 0.0 && d <= hi, "横向位置 {d} 跑出跑道带");
        }
    }

    #[test]
    fn lane_plan_mostly_sits_on_sub_lane_centres() {
        let st = stadium();
        let p = plan(690, &st, 7);
        let total = st.lanes * PARTS_PER_LANE;
        // 绝大多数时间是「某个 1/5 子道的中线上」，只有变道过渡才离开。
        let on_centre = p
            .d
            .iter()
            .filter(|d| (0..total).any(|k| (**d - Stadium::part_center(k)).abs() < 1e-9))
            .count();
        assert!(
            on_centre as f64 / p.d.len() as f64 > 0.85,
            "只有 {}% 的点贴在子道中线上",
            on_centre * 100 / p.d.len()
        );
    }

    #[test]
    fn lane_changes_are_not_instant() {
        let st = stadium();
        let p = plan(690, &st, 11);
        let mut worst = 0.0f64;
        for w in p.d.windows(2) {
            worst = worst.max((w[1] - w[0]).abs());
        }
        // 最快的变道：5/5 道宽（1.22 m）用 2 秒，S 形峰值约 0.96 m/s
        assert!(worst < 1.0, "一秒内横移了 {worst:.2} 米");
    }

    #[test]
    fn sub_lane_changes_cover_fifths_and_speeds() {
        let st = stadium();
        let mut amounts = std::collections::BTreeSet::new();
        let mut fast = 0usize;
        let mut slow = 0usize;
        for seed in 0..24i64 {
            let p = plan(690, &st, seed);
            for ev in &p.move_events {
                let delta = ev.to.abs_diff(ev.from);
                assert!(
                    (1..=PARTS_PER_LANE).contains(&delta),
                    "变道幅度 {delta}/5 不在 1/5~5/5：{ev:?}"
                );
                if ev.fast {
                    assert!((2..=3).contains(&ev.dur), "快速变道时长 {ev:?}");
                    fast += 1;
                } else {
                    assert!((4..=7).contains(&ev.dur), "慢速变道时长 {ev:?}");
                    slow += 1;
                }
                amounts.insert(delta);
            }
        }
        assert_eq!(
            amounts.len(),
            PARTS_PER_LANE,
            "1/5~5/5 五种变道幅度都应出现：{:?}",
            amounts
        );
        assert!(fast > 0 && slow > 0, "慢速 / 快速变道都应出现");
        println!("变道幅度 {:?} · 快速 {fast} 次 / 慢速 {slow} 次", amounts);
    }

    #[test]
    fn rate_limit_caps_acceleration_and_deceleration() {
        let target = vec![3.0, 3.0, 0.0, 0.0, 4.0, 4.0];
        let v = rate_limit(&target);
        for w in v.windows(2) {
            let dv = w[1] - w[0];
            assert!(dv <= ACCEL_MAX_MPS2 + 1e-9, "加速度 {dv} 超限");
            assert!(dv >= -DECEL_MAX_MPS2 - 1e-9, "减速度 {dv} 超限");
        }
    }

    #[test]
    fn rate_limit_caps_top_speed() {
        let target = vec![10.0; 8];
        let v = rate_limit(&target);
        assert!(
            v.iter().all(|x| *x <= MAX_SPEED_MPS + 1e-9),
            "速度超过上限：{v:?}"
        );
    }

    #[test]
    fn pauses_reach_a_standstill() {
        let st = stadium();
        let p = plan(690, &st, 20240101);
        let target: Vec<f64> = p.mult.iter().map(|m| m * 2.9).collect();
        let v = rate_limit(&target);
        assert!(
            v.iter().any(|x| *x < 0.15),
            "整条轨迹没有出现过停顿"
        );
    }
}
