//! The station map: the resident at the centre, its stations on a ring, and
//! what is moving between them. Drawn on the server as one SVG; animations
//! are phased from the server clock, so replacing the SVG never restarts them.

use std::hash::{Hash, Hasher};

use chaos_ipc::ProcessId;
use chaos_kern::activity::{Station, TurnOutcome};
use serde::Serialize;

use super::super::board::{Board, STATIONS};
use super::super::view::{Widget, name};

const WIDTH: f64 = 720.0;
const HEIGHT: f64 = 520.0;
const CX: f64 = WIDTH / 2.0;
/// Above centre: labels hang below each node, so the bottom needs the room.
const CY: f64 = 248.0;
const RX: f64 = 270.0;
const RY: f64 = 196.0;
const NODE_R: f64 = 26.0;
const CORE_R: f64 = 58.0;
const PACKET_S: f64 = 1.6;
const GLITCH_S: f64 = 4.0;
const SHOCK_S: f64 = 2.4;
const BREATH_MS: i64 = 2_400;
const ORBIT_MS: i64 = 14_000;
const ROUTE_STOPS: usize = 7;
/// Session colours; a session keeps its colour for as long as it lives.
pub(super) const HUES: usize = 8;

#[derive(Serialize)]
pub(in crate::monitor) struct Map {
    pub width: f64,
    pub height: f64,
    /// Contour rings around the core: (rx, ry).
    pub rings: Vec<(f64, f64)>,
    /// Phase of the shared breathing loop, so every redraw stays in step.
    pub breath: String,
    /// The stations most recently visited, oldest first.
    pub route: Vec<String>,
    pub core: Core,
    pub nodes: Vec<Node>,
    pub packets: Vec<Packet>,
    pub legs: Vec<Leg>,
    /// Minions still at work, circling the core in their session's colour.
    pub orbits: Vec<Orbit>,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Orbit {
    pub hue: usize,
    pub radius: f64,
    pub delay: String,
    pub name: String,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Core {
    pub x: f64,
    pub y: f64,
    pub r: f64,
    pub working: usize,
    pub sessions: usize,
    /// The model a working session last asked, if any.
    pub model: Option<String>,
    /// The fullest session's context, drawn as the ring around the core.
    pub context: Option<u8>,
    pub ring_r: f64,
    pub ring_track: String,
    pub ring_fill: String,
    /// Seconds into the turn-end shockwave, while it is still playing.
    pub shock: Option<Phase>,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Phase {
    pub delay: String,
    pub tone: &'static str,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Node {
    pub station: String,
    pub x: f64,
    pub y: f64,
    pub r: f64,
    pub label_y: f64,
    pub spoke: String,
    pub active: usize,
    pub done: u64,
    pub failed: u64,
    pub glitch: Option<Phase>,
    pub pips: Vec<Pip>,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Pip {
    pub x: f64,
    pub y: f64,
    pub hue: usize,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Packet {
    pub station: String,
    pub path: String,
    pub hue: usize,
    pub dur: f64,
    /// The packet and the sparks trailing it, each a little behind.
    pub trail: Vec<Spark>,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Spark {
    pub begin: String,
    pub r: f64,
    pub opacity: f64,
}

#[derive(Serialize)]
pub(in crate::monitor) struct Leg {
    pub path: String,
    pub opacity: f64,
    pub newest: bool,
}

impl Widget for Map {
    const NAME: &'static str = "map";
}

pub(in crate::monitor) fn hue(id: &ProcessId) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    id.to_string().hash(&mut hasher);
    (hasher.finish() % HUES as u64) as usize
}

fn position(index: usize) -> (f64, f64) {
    // Start at the top and go clockwise.
    let angle =
        -std::f64::consts::FRAC_PI_2 + index as f64 * std::f64::consts::TAU / STATIONS.len() as f64;
    (CX + RX * angle.cos(), CY + RY * angle.sin())
}

/// A gentle curve from the core's rim to the station's rim.
fn spoke(x: f64, y: f64) -> String {
    let (dx, dy) = (x - CX, y - CY);
    let length = dx.hypot(dy);
    let (ux, uy) = (dx / length, dy / length);
    let (x0, y0) = (CX + ux * CORE_R, CY + uy * CORE_R);
    let (x1, y1) = (x - ux * NODE_R, y - uy * NODE_R);
    let (mx, my) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (qx, qy) = (mx - uy * 18.0, my + ux * 18.0);
    format!("M{x0:.1} {y0:.1} Q{qx:.1} {qy:.1} {x1:.1} {y1:.1}")
}

/// Station to station, bent toward the core so legs never cross a node.
fn leg((x0, y0): (f64, f64), (x1, y1): (f64, f64)) -> String {
    let (mx, my) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
    let (qx, qy) = (mx + (CX - mx) * 0.45, my + (CY - my) * 0.45);
    format!("M{x0:.1} {y0:.1} Q{qx:.1} {qy:.1} {x1:.1} {y1:.1}")
}

/// How far into a one-shot animation of `length` seconds we are, if it is
/// still playing; as a negative delay so a fresh SVG picks up mid-way.
fn one_shot(now_ms: i64, at_ms: i64, length: f64) -> Option<String> {
    let age = (now_ms - at_ms).max(0) as f64 / 1_000.0;
    (age < length).then(|| format!("-{age:.2}s"))
}

/// The last distinct stops, oldest first, whichever machines made them.
fn recent_stops(board: &Board) -> Vec<Station> {
    let mut stops: Vec<Station> = Vec::new();
    for (_, station, _) in &board.route {
        if stops.last() != Some(station) {
            stops.push(*station);
        }
    }
    let skip = stops.len().saturating_sub(ROUTE_STOPS);
    stops.split_off(skip)
}

impl Map {
    pub(in crate::monitor) fn from(board: &Board, now_ms: i64) -> Self {
        let mut nodes = Vec::with_capacity(STATIONS.len());
        let mut packets = Vec::new();
        for (index, station) in STATIONS.iter().enumerate() {
            let (x, y) = position(index);
            let path = spoke(x, y);
            let tally = board
                .stations
                .iter()
                .filter(|((_, s), _)| s == station)
                .fold(super::super::board::Tally::default(), |sum, (_, t)| {
                    super::super::board::Tally {
                        done: sum.done + t.done,
                        failed: sum.failed + t.failed,
                        failed_at_ms: sum.failed_at_ms.max(t.failed_at_ms),
                    }
                });
            let mut pips = Vec::new();
            let mut active = 0;
            for (id, session) in &board.sessions {
                let calls: Vec<_> = session
                    .calls
                    .values()
                    .filter(|call| call.station == *station)
                    .collect();
                if calls.is_empty() {
                    continue;
                }
                active += calls.len();
                let hue = hue(id);
                let angle = -2.2 + pips.len() as f64 * 0.42;
                pips.push(Pip {
                    x: x + (NODE_R + 7.0) * angle.cos(),
                    y: y + (NODE_R + 7.0) * angle.sin(),
                    hue,
                });
                for call in calls {
                    let elapsed = (now_ms - call.started_ms).max(0) as f64 / 1_000.0;
                    packets.push(Packet {
                        station: name(station),
                        path: path.clone(),
                        hue,
                        dur: PACKET_S,
                        trail: (0..4)
                            .map(|spark| {
                                let lag = f64::from(spark) * 0.05;
                                Spark {
                                    begin: format!("-{:.2}s", (elapsed - lag).rem_euclid(PACKET_S)),
                                    r: 3.6 - f64::from(spark) * 0.7,
                                    opacity: 1.0 - f64::from(spark) * 0.24,
                                }
                            })
                            .collect(),
                    });
                }
            }
            nodes.push(Node {
                station: name(station),
                x,
                y,
                r: NODE_R,
                label_y: y + NODE_R + 18.0,
                spoke: path,
                active,
                done: tally.done,
                failed: tally.failed,
                glitch: tally
                    .failed_at_ms
                    .and_then(|at| one_shot(now_ms, at, GLITCH_S))
                    .map(|delay| Phase { delay, tone: "bad" }),
                pips,
            });
        }
        let at = |station: &Station| {
            STATIONS
                .iter()
                .position(|candidate| candidate == station)
                .map(position)
        };
        let route = recent_stops(board);
        let stops: Vec<_> = route.iter().filter_map(at).collect();
        let count = stops.len().saturating_sub(1);
        let legs = stops
            .windows(2)
            .enumerate()
            .map(|(index, pair)| Leg {
                path: leg(pair[0], pair[1]),
                opacity: 0.12 + 0.5 * (index + 1) as f64 / count.max(1) as f64,
                newest: index + 1 == count,
            })
            .collect();
        let working = board.sessions.values().filter(|s| s.working).count();
        let model = board
            .sessions
            .values()
            .filter(|s| s.working)
            .max_by_key(|s| s.last_at_ms)
            .or_else(|| board.sessions.values().max_by_key(|s| s.last_at_ms))
            .and_then(|s| s.model.clone());
        let context = board
            .sessions
            .values()
            .filter_map(|s| {
                let (used, window) = s.context?;
                let window = window.filter(|w| *w > 0)?;
                Some(((used.max(0) * 100) / window).min(100) as u8)
            })
            .max();
        let ring_r = CORE_R + 9.0;
        let mut running: Vec<_> = board
            .sessions
            .iter()
            .filter(|(_, s)| s.parent.is_some() && !s.closed && s.working)
            .collect();
        running.sort_by_key(|(_, s)| s.last_at_ms);
        let count = running.len().max(1) as i64;
        let orbits = running
            .iter()
            .enumerate()
            .map(|(index, (id, session))| Orbit {
                hue: hue(id),
                radius: ring_r + 14.0 + (index % 2) as f64 * 9.0,
                // Spread evenly, and keep turning from where the clock says.
                delay: format!(
                    "-{:.2}s",
                    ((now_ms + index as i64 * ORBIT_MS / count).rem_euclid(ORBIT_MS)) as f64
                        / 1_000.0
                ),
                name: session.nickname.clone().unwrap_or_default(),
            })
            .collect();
        let circumference = std::f64::consts::TAU * ring_r;
        let filled = circumference * f64::from(context.unwrap_or(0)) / 100.0;
        Self {
            width: WIDTH,
            height: HEIGHT,
            rings: [0.42, 0.71, 1.0, 1.12]
                .iter()
                .map(|scale| (RX * scale, RY * scale))
                .collect(),
            breath: format!("-{:.2}s", (now_ms.rem_euclid(BREATH_MS)) as f64 / 1_000.0),
            route: route.iter().map(name).collect(),
            core: Core {
                x: CX,
                y: CY,
                r: CORE_R,
                working,
                sessions: board.sessions.len(),
                model,
                context,
                ring_r,
                ring_track: format!("{circumference:.1}"),
                ring_fill: format!("{filled:.1} {circumference:.1}"),
                shock: board.turn_ended.and_then(|(at, outcome)| {
                    one_shot(now_ms, at, SHOCK_S).map(|delay| Phase {
                        delay,
                        tone: match outcome {
                            TurnOutcome::Completed => "good",
                            TurnOutcome::Aborted => "bad",
                        },
                    })
                }),
            },
            nodes,
            packets,
            legs,
            orbits,
        }
    }
}
