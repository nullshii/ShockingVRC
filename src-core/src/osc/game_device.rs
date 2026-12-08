use std::collections::HashMap;
use std::time::Instant;

use crate::dsp::{UkfParams, UkfState, UnscentedKalman};

use super::types::{AdvancedContactParams, OldZoneType, OscValue, SenderType, ZoneEvent, ZoneProtocol};

const NATIVE_TOUCH_SPEED_SCALE: f32 = 5.0;
const MIN_DEPTH_LENGTH_METERS: f32 = 0.05;

pub struct GameDevice {
    pub zone_type: OldZoneType,
    pub id: String,
    pub is_tps: bool,
    pub protocol: ZoneProtocol,
    values: HashMap<String, OscValue>,
    pen_others_len: f32,
    pen_self_len: f32,
    sps3_legacy_len_self: Option<f32>,
    sps3_legacy_len_others: Option<f32>,
    velocity_scale: f32,
    ukf: UnscentedKalman,
    ukf_initialised: bool,
    epoch: Instant,
    last_state: UkfState,
    last_level: f32,
    last_native_velocity: Option<f32>,
}

impl GameDevice {
    pub fn new(zone_type: OldZoneType, id: String, is_tps: bool) -> Self {
        Self::with_ukf_params(zone_type, id, is_tps, UkfParams::default())
    }

    pub fn with_ukf_params(zone_type: OldZoneType, id: String, is_tps: bool, params: UkfParams) -> Self {
        let protocol = if is_tps {
            ZoneProtocol::Tps
        } else {
            ZoneProtocol::Legacy
        };
        Self::with_protocol(zone_type, id, protocol, params)
    }

    pub fn with_protocol(zone_type: OldZoneType, id: String, protocol: ZoneProtocol, params: UkfParams) -> Self {
        Self {
            zone_type,
            id,
            is_tps: protocol == ZoneProtocol::Tps,
            protocol,
            values: HashMap::new(),
            pen_others_len: 0.0,
            pen_self_len: 0.0,
            sps3_legacy_len_self: None,
            sps3_legacy_len_others: None,
            velocity_scale: 1.0,
            ukf: UnscentedKalman::new(params),
            ukf_initialised: false,
            epoch: Instant::now(),
            last_state: UkfState::default(),
            last_level: 0.0,
            last_native_velocity: None,
        }
    }

    pub fn is_sps3(&self) -> bool {
        self.protocol == ZoneProtocol::Sps3
    }

    pub fn set_ukf_params(&mut self, params: UkfParams) {
        self.ukf.set_params(params);
    }

    pub fn set_velocity_scale(&mut self, scale: f32) {
        self.velocity_scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        self.last_native_velocity = self.compute_native_velocity();
    }

    pub fn reset_filter(&mut self) {
        self.ukf.reset();
        self.ukf_initialised = false;
        self.last_state = UkfState::default();
        self.last_level = 0.0;
    }

    pub fn has_value(&self, contact: &str) -> bool {
        self.values.contains_key(contact)
    }

    pub fn set_value(&mut self, contact: &str, value: OscValue) {
        self.values.insert(contact.to_string(), value);
        match self.protocol {
            ZoneProtocol::Legacy => self.refresh_pen_len(contact),
            ZoneProtocol::Sps3 if self.zone_type == OldZoneType::Orf => {
                for base in ["DepthSelf", "DepthOthers"] {
                    if contact == "DepthRadius"
                        || contact == base
                        || contact.strip_prefix(base).is_some_and(|rest| {
                            rest == "_PointSeparation"
                                || rest == "_SenderLossyScaleZ"
                                || rest.starts_with("_CollisionTag_")
                        })
                    {
                        self.refresh_sps3_socket_length(base);
                    }
                }
            }
            _ => {}
        }

        let level = self.compute_level();
        if !self.ukf_initialised || Self::affects_level(contact) || (level - self.last_level).abs() > 1e-6 {
            let t = self.epoch.elapsed().as_secs_f32();
            self.last_state = self.ukf.update(t, level);
            self.ukf_initialised = true;
            self.last_level = level;
        }
        self.last_native_velocity = self.compute_native_velocity();
    }

    pub fn ukf_state(&self) -> UkfState {
        self.last_state
    }

    fn affects_level(contact: &str) -> bool {
        !(contact.ends_with("_SenderType")
            || contact.ends_with("_SenderLocalPositionX")
            || contact.ends_with("_SenderLocalPositionY")
            || contact.ends_with("_SenderLocalPositionZ")
            || contact.ends_with("_SenderLossyScaleX")
            || contact.ends_with("_SenderLossyScaleY")
            || contact.ends_with("_SenderVelocityX")
            || contact.ends_with("_SenderVelocityY")
            || contact.ends_with("_SenderVelocityZ")
            || contact.ends_with("_SenderVelocityMagnitude")
            || contact.ends_with("_ProximitySpeed"))
    }

    /// While `Tip < 1` the penetrator is partially inserted and we can measure
    fn refresh_pen_len(&mut self, updated: &str) {
        match updated {
            "PenOthersNewTip" | "PenOthersNewRoot" => {
                if let (Some(tip), Some(root)) = (
                    self.values.get("PenOthersNewTip").map(|v| v.as_float()),
                    self.values.get("PenOthersNewRoot").map(|v| v.as_float()),
                ) {
                    if tip < 1.0 {
                        // clamp to a tiny positive value to avoid divide-by-zero later
                        self.pen_others_len = (tip - root).max(0.001);
                    }
                }
            }
            "PenSelfNewTip" | "PenSelfNewRoot" => {
                if let (Some(tip), Some(root)) = (
                    self.values.get("PenSelfNewTip").map(|v| v.as_float()),
                    self.values.get("PenSelfNewRoot").map(|v| v.as_float()),
                ) {
                    if tip < 1.0 {
                        self.pen_self_len = (tip - root).max(0.001);
                    }
                }
            }
            _ => {}
        }
    }

    fn new_pen_level(&self, is_self: bool) -> Option<f32> {
        let (root_key, tip_key, saved_len) = if is_self {
            ("PenSelfNewRoot", "PenSelfNewTip", self.pen_self_len)
        } else {
            ("PenOthersNewRoot", "PenOthersNewTip", self.pen_others_len)
        };

        let root_val = self.values.get(root_key)?.as_float();

        let length = if saved_len > 0.0 {
            saved_len
        } else {
            let tip_val = self.values.get(tip_key)?.as_float();
            if tip_val < 1.0 {
                (tip_val - root_val).max(0.001)
            } else {
                return None;
            }
        };

        let threshold = (1.0 - length).max(0.0);

        if root_val <= threshold {
            Some(0.0)
        } else {
            Some(((root_val - threshold) / length).clamp(0.0, 1.0))
        }
    }

    fn is_native_sps3_plug(&self, base: &str) -> bool {
        let prefix = format!("{base}_CollisionTag_SPS/Plug/");
        self.values
            .iter()
            .any(|(k, v)| k.starts_with(&prefix) && v.is_truthy_tag())
    }

    fn refresh_sps3_socket_length(&mut self, base: &str) {
        let prox = self.get_float_opt(base);
        let sep = self.get_float_opt(&format!("{base}_PointSeparation"));
        let is_present =
            matches!((prox, sep), (Some(p), Some(s)) if p.is_finite() && p > 0.0 && s.is_finite() && s >= 0.0);

        if !is_present || self.is_native_sps3_plug(base) {
            self.set_sps3_legacy_len(base, None);
            return;
        }

        let (prox, sep) = (prox.unwrap(), sep.unwrap());
        let cached = self.get_sps3_legacy_len(base);
        if prox >= 1.0 && cached.is_some() {
            return;
        }

        let Some(radius) = self.get_float_opt("DepthRadius") else {
            return;
        };
        if !radius.is_finite() || radius <= 0.0 {
            return;
        }

        let estimate = sep - radius * (1.0 - prox);
        if estimate.is_finite() && estimate > 0.0 && estimate <= 3.0 {
            self.set_sps3_legacy_len(base, Some(estimate));
        } else {
            self.set_sps3_legacy_len(base, None);
        }
    }

    fn get_sps3_legacy_len(&self, base: &str) -> Option<f32> {
        if base == "DepthSelf" {
            self.sps3_legacy_len_self
        } else {
            self.sps3_legacy_len_others
        }
    }

    fn set_sps3_legacy_len(&mut self, base: &str, value: Option<f32>) {
        if base == "DepthSelf" {
            self.sps3_legacy_len_self = value;
        } else {
            self.sps3_legacy_len_others = value;
        }
    }

    fn sps3_plug_length(&self, base: &str) -> Option<f32> {
        match self.zone_type {
            OldZoneType::Pen => {
                let m1 = self.get_float_opt("LengthMult1")?;
                let m2 = self.get_float_opt("LengthMult2")?;
                if !m1.is_finite() || m1 <= 0.0 || !m2.is_finite() || m2 <= 0.0 {
                    return None;
                }
                let len = m1 * m2;
                (len.is_finite() && len > 0.0).then_some(len)
            }
            OldZoneType::Orf => {
                if self.is_native_sps3_plug(base) {
                    let len = self.get_float_opt(&format!("{base}_SenderLossyScaleZ"))?;
                    (len.is_finite() && len > 0.0).then_some(len)
                } else {
                    self.get_sps3_legacy_len(base)
                }
            }
            _ => None,
        }
    }

    fn sps3_depth_and_length(&self, is_self: bool) -> (f32, Option<f32>) {
        let base = if is_self { "DepthSelf" } else { "DepthOthers" };
        let Some(prox) = self.get_float_opt(base) else {
            return (0.0, None);
        };
        let Some(sep) = self.get_float_opt(&format!("{base}_PointSeparation")) else {
            return (0.0, None);
        };
        if !prox.is_finite() || prox <= 0.0 || !sep.is_finite() || sep < 0.0 {
            return (0.0, None);
        }
        let Some(length) = self.sps3_plug_length(base) else {
            return (0.0, None);
        };
        if !length.is_finite() || length <= 0.0 {
            return (0.0, None);
        }
        let depth = (1.0 - sep / length).clamp(0.0, 1.0);
        (depth, Some(length))
    }

    pub fn advanced_params(&self, contact: &str) -> AdvancedContactParams {
        let f = |suffix: &str| {
            self.get_float_opt(&format!("{contact}_{suffix}"))
                .filter(|v| v.is_finite())
        };
        let vec3 = |prefix: &str| {
            let x = f(&format!("{prefix}X"));
            let y = f(&format!("{prefix}Y"));
            let z = f(&format!("{prefix}Z"));
            if x.is_some() || y.is_some() || z.is_some() {
                Some([x.unwrap_or(0.0), y.unwrap_or(0.0), z.unwrap_or(0.0)])
            } else {
                None
            }
        };
        let sender_type = self
            .values
            .get(&format!("{contact}_SenderType"))
            .map(|v| SenderType::from_i32(v.as_int()));

        AdvancedContactParams {
            sender_type,
            sender_local_position: vec3("SenderLocalPosition"),
            sender_lossy_scale: vec3("SenderLossyScale"),
            sender_velocity: vec3("SenderVelocity"),
            sender_velocity_magnitude: f("SenderVelocityMagnitude"),
            point_separation: f("PointSeparation"),
            proximity_speed: f("ProximitySpeed"),
        }
    }

    pub fn matching_collision_tags(&self, contact: &str) -> Vec<String> {
        let prefix = format!("{contact}_CollisionTag_");
        let mut tags: Vec<String> = self
            .values
            .iter()
            .filter_map(|(k, v)| {
                k.strip_prefix(&prefix)
                    .filter(|_| v.is_truthy_tag())
                    .map(str::to_string)
            })
            .collect();
        tags.sort();
        tags
    }

    fn raw_native_speed_mps(&self, base: &str) -> Option<f32> {
        let mag_key = format!("{base}_SenderVelocityMagnitude");
        if let Some(val) = self.values.get(&mag_key) {
            let speed = val.as_float();
            return Some(if speed.is_finite() && speed > 0.0 { speed } else { 0.0 });
        }
        let x = self.values.get(&format!("{base}_SenderVelocityX"));
        let y = self.values.get(&format!("{base}_SenderVelocityY"));
        let z = self.values.get(&format!("{base}_SenderVelocityZ"));
        if x.is_some() || y.is_some() || z.is_some() {
            let finite = |o: Option<&OscValue>| o.map(|v| v.as_float()).filter(|v| v.is_finite()).unwrap_or(0.0);
            let (vx, vy, vz) = (finite(x), finite(y), finite(z));
            let mag = (vx * vx + vy * vy + vz * vz).sqrt();
            return Some(if mag.is_finite() { mag } else { 0.0 });
        }
        None
    }

    fn touch_native_speed(&self, base: &str) -> Option<f32> {
        if let Some(mps) = self.raw_native_speed_mps(base) {
            return Some(mps * self.velocity_scale * NATIVE_TOUCH_SPEED_SCALE);
        }
        let ps_key = format!("{base}_ProximitySpeed");
        if let Some(val) = self.values.get(&ps_key) {
            let ps = val.as_float();
            return Some(if ps.is_finite() { ps.abs() } else { 0.0 });
        }
        None
    }

    fn depth_native_speed(&self, base: &str, length: Option<f32>) -> Option<f32> {
        let mps = self.raw_native_speed_mps(base)?;
        let len = length.unwrap_or(0.2).max(MIN_DEPTH_LENGTH_METERS);
        Some(mps / len)
    }

    fn compute_native_velocity(&self) -> Option<f32> {
        let mut has_any_native = false;
        let mut active_with_native = false;
        let mut active_without_native = false;
        let mut max_native = 0.0f32;

        let mut consider = |level: f32, speed: Option<f32>| {
            if speed.is_some() {
                has_any_native = true;
            }
            if level > 0.0 {
                match speed {
                    Some(s) => {
                        active_with_native = true;
                        max_native = max_native.max(s);
                    }
                    None => {
                        active_without_native = true;
                    }
                }
            }
        };

        match (self.zone_type, self.protocol) {
            (OldZoneType::Pen | OldZoneType::Orf, ZoneProtocol::Sps3) => {
                let (d_self, l_self) = self.sps3_depth_and_length(true);
                let (d_others, l_others) = self.sps3_depth_and_length(false);
                consider(d_self, self.depth_native_speed("DepthSelf", l_self));
                consider(d_others, self.depth_native_speed("DepthOthers", l_others));
                consider(self.get_float("TouchSelf"), self.touch_native_speed("TouchSelf"));
                consider(self.get_float("TouchOthers"), self.touch_native_speed("TouchOthers"));
                consider(self.get_float("FrotOthers"), self.touch_native_speed("FrotOthers"));
            }
            (OldZoneType::Touch, _) => {
                consider(self.get_float("Self"), self.touch_native_speed("Self"));
                consider(self.get_float("Others"), self.touch_native_speed("Others"));
            }
            (OldZoneType::Pen, ZoneProtocol::Legacy) => {
                let touch_self = if self.get_bool("TouchSelfClose") {
                    self.get_float("TouchSelf")
                } else {
                    0.0
                };
                let touch_others = if self.get_bool("TouchOthersClose") {
                    self.get_float("TouchOthers")
                } else {
                    0.0
                };
                let frot_others = if self.get_bool("FrotOthersClose") {
                    self.get_float("FrotOthers")
                } else {
                    0.0
                };
                let pen_self = self.new_pen_level(true).unwrap_or_else(|| self.get_float("PenSelf"));
                let pen_others = self.new_pen_level(false).unwrap_or_else(|| self.get_float("PenOthers"));
                consider(touch_self, self.touch_native_speed("TouchSelf"));
                consider(touch_others, self.touch_native_speed("TouchOthers"));
                consider(frot_others, self.touch_native_speed("FrotOthers"));
                consider(pen_self, self.touch_native_speed("PenSelf"));
                consider(pen_others, self.touch_native_speed("PenOthers"));
            }
            (OldZoneType::Orf, ZoneProtocol::Legacy) => {
                let touch_self = if self.get_bool("TouchSelfClose") {
                    self.get_float("TouchSelf")
                } else {
                    0.0
                };
                let touch_others = if self.get_bool("TouchOthersClose") {
                    self.get_float("TouchOthers")
                } else {
                    0.0
                };
                let frot_others = if self.get_bool_opt("FrotOthersClose").unwrap_or(true) {
                    self.get_float("FrotOthers")
                } else {
                    0.0
                };
                let pen_self = self.new_pen_level(true).unwrap_or_else(|| self.get_float("PenSelf"));
                let pen_others = self.new_pen_level(false).unwrap_or_else(|| {
                    if self.get_bool_opt("PenOthersClose").unwrap_or(true) {
                        self.get_float("PenOthers")
                    } else {
                        0.0
                    }
                });
                consider(touch_self, self.touch_native_speed("TouchSelf"));
                consider(touch_others, self.touch_native_speed("TouchOthers"));
                consider(frot_others, self.touch_native_speed("FrotOthers"));
                consider(pen_self, self.touch_native_speed("PenSelf"));
                consider(pen_others, self.touch_native_speed("PenOthers"));
                consider(self.get_float("Depth_In"), None);
            }
            _ => return None,
        }

        if !has_any_native {
            return None;
        }
        if active_with_native {
            if active_without_native {
                Some(max_native.max(self.last_state.velocity.abs()))
            } else {
                Some(max_native)
            }
        } else if active_without_native {
            None
        } else {
            Some(0.0)
        }
    }

    fn get_float_opt(&self, key: &str) -> Option<f32> {
        self.values.get(key).map(|v| v.as_float())
    }

    fn get_float(&self, key: &str) -> f32 {
        self.get_float_opt(key)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0)
            .max(0.0)
    }

    fn get_bool_opt(&self, key: &str) -> Option<bool> {
        self.values.get(key).map(|v| v.as_bool())
    }

    fn get_bool(&self, key: &str) -> bool {
        self.get_bool_opt(key).unwrap_or(false)
    }

    /// Compute stimulation level in [0.0, 1.0] from all active contacts.
    pub fn compute_level(&self) -> f32 {
        match self.zone_type {
            OldZoneType::Any => 0.0,
            OldZoneType::Pen => self.compute_pen_level(),
            OldZoneType::Orf => self.compute_orf_level(),
            OldZoneType::Touch => self.compute_touch_level(),
            // DGB: the OSC value IS the level — no contact hierarchy
            OldZoneType::DGB => self.get_float("Value").clamp(0.0, 1.0),
        }
    }

    fn compute_pen_level(&self) -> f32 {
        match self.protocol {
            ZoneProtocol::Sps3 => self.compute_sps3_level(),
            ZoneProtocol::Tps => [
                self.get_float("RootRoot"),
                self.get_float("PenOthers"),
                self.get_float("PenSelf"),
            ]
            .into_iter()
            .fold(0.0f32, f32::max)
            .clamp(0.0, 1.0),
            ZoneProtocol::Legacy => {
                let touch_self = if self.get_bool("TouchSelfClose") {
                    self.get_float("TouchSelf")
                } else {
                    0.0
                };
                let touch_others = if self.get_bool("TouchOthersClose") {
                    self.get_float("TouchOthers")
                } else {
                    0.0
                };

                let pen_self = self.new_pen_level(true).unwrap_or_else(|| self.get_float("PenSelf"));
                let pen_others = self.new_pen_level(false).unwrap_or_else(|| self.get_float("PenOthers"));

                let frot_others = if self.get_bool("FrotOthersClose") {
                    self.get_float("FrotOthers")
                } else {
                    0.0
                };

                [touch_self, touch_others, pen_self, pen_others, frot_others]
                    .into_iter()
                    .fold(0.0f32, f32::max)
                    .clamp(0.0, 1.0)
            }
        }
    }

    fn compute_orf_level(&self) -> f32 {
        match self.protocol {
            ZoneProtocol::Sps3 => self.compute_sps3_level(),
            ZoneProtocol::Tps => self.get_float("Depth_In").clamp(0.0, 1.0),
            ZoneProtocol::Legacy => {
                let touch_self = if self.get_bool("TouchSelfClose") {
                    self.get_float("TouchSelf")
                } else {
                    0.0
                };
                let touch_others = if self.get_bool("TouchOthersClose") {
                    self.get_float("TouchOthers")
                } else {
                    0.0
                };

                let pen_self = self.new_pen_level(true).unwrap_or_else(|| self.get_float("PenSelf"));

                let pen_others = self.new_pen_level(false).unwrap_or_else(|| {
                    let close = self.get_bool_opt("PenOthersClose");
                    if close.unwrap_or(true) {
                        self.get_float("PenOthers")
                    } else {
                        0.0
                    }
                });

                let frot_others = if self.get_bool_opt("FrotOthersClose").unwrap_or(true) {
                    self.get_float("FrotOthers")
                } else {
                    0.0
                };

                let depth_in = self.get_float("Depth_In");

                [touch_self, touch_others, pen_self, pen_others, frot_others, depth_in]
                    .into_iter()
                    .fold(0.0f32, f32::max)
                    .clamp(0.0, 1.0)
            }
        }
    }

    fn compute_sps3_level(&self) -> f32 {
        let (depth_self, _) = self.sps3_depth_and_length(true);
        let (depth_others, _) = self.sps3_depth_and_length(false);
        let touch_self = self.get_float("TouchSelf");
        let touch_others = self.get_float("TouchOthers");
        let frot_others = self.get_float("FrotOthers");

        [depth_self, depth_others, touch_self, touch_others, frot_others]
            .into_iter()
            .fold(0.0f32, f32::max)
            .clamp(0.0, 1.0)
    }

    fn compute_touch_level(&self) -> f32 {
        self.get_float("Self").max(self.get_float("Others")).clamp(0.0, 1.0)
    }


    pub fn to_event(&self) -> ZoneEvent {
        let s = self.last_state;
        let level = s.position.clamp(0.0, 1.0);
        ZoneEvent {
            zone_type: self.zone_type,
            id: self.id.clone(),
            is_tps: self.is_tps,
            level,
            velocity: self.last_native_velocity.unwrap_or(s.velocity),
            acceleration: s.acceleration,
            recoil: s.jerk.abs(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 1e-5, "expected {expected}, got {actual}");
    }

    fn sps3(zone_type: OldZoneType) -> GameDevice {
        GameDevice::with_protocol(zone_type, "Test".into(), ZoneProtocol::Sps3, UkfParams::default())
    }

    fn legacy(zone_type: OldZoneType) -> GameDevice {
        GameDevice::with_protocol(zone_type, "Test".into(), ZoneProtocol::Legacy, UkfParams::default())
    }

    fn tps(zone_type: OldZoneType) -> GameDevice {
        GameDevice::with_protocol(zone_type, "Test".into(), ZoneProtocol::Tps, UkfParams::default())
    }

    #[test]
    fn sps3_plug_depth_uses_live_length_multipliers_and_point_separation() {
        for contact in ["DepthSelf", "DepthOthers"] {
            let mut plug = sps3(OldZoneType::Pen);
            plug.set_value("LengthMult1", OscValue::Float(0.01));
            plug.set_value("LengthMult2", OscValue::Float(40.0));
            plug.set_value(contact, OscValue::Float(1.0));
            plug.set_value(&format!("{contact}_PointSeparation"), OscValue::Float(0.1));
            near(plug.compute_level(), 0.75);

            plug.set_value("LengthMult1", OscValue::Float(0.02));
            near(plug.compute_level(), 0.875);

            plug.set_value(&format!("{contact}_PointSeparation"), OscValue::Float(0.0));
            near(plug.compute_level(), 1.0);

            plug.set_value(&format!("{contact}_PointSeparation"), OscValue::Float(1.0));
            near(plug.compute_level(), 0.0);

            plug.set_value(&format!("{contact}_PointSeparation"), OscValue::Float(-1.0));
            near(plug.compute_level(), 0.0);
        }
    }

    #[test]
    fn sps3_plug_invalid_length_never_produces_depth() {
        for bad in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let mut plug = sps3(OldZoneType::Pen);
            plug.set_value("LengthMult1", OscValue::Float(bad));
            plug.set_value("LengthMult2", OscValue::Float(40.0));
            plug.set_value("DepthOthers", OscValue::Float(1.0));
            plug.set_value("DepthOthers_PointSeparation", OscValue::Float(0.0));
            assert_eq!(plug.compute_level(), 0.0, "bad multiplier {bad}");
        }

        let mut plug = sps3(OldZoneType::Pen);
        plug.set_value("DepthOthers", OscValue::Float(1.0));
        plug.set_value("DepthOthers_PointSeparation", OscValue::Float(0.0));
        assert_eq!(plug.compute_level(), 0.0);
    }

    #[test]
    fn sps3_socket_native_plug_uses_collision_tag_and_lossy_scale_z() {
        for contact in ["DepthSelf", "DepthOthers"] {
            let mut socket = sps3(OldZoneType::Orf);
            socket.set_value(contact, OscValue::Float(1.0));
            socket.set_value(&format!("{contact}_PointSeparation"), OscValue::Float(0.1));
            socket.set_value(&format!("{contact}_SenderLossyScaleZ"), OscValue::Float(0.4));
            socket.set_value(&format!("{contact}_CollisionTag_SPS/Plug/_public"), OscValue::Bool(true));
            near(socket.compute_level(), 0.75);

            socket.set_value(&format!("{contact}_SenderLossyScaleZ"), OscValue::Float(0.8));
            near(socket.compute_level(), 0.875);

            socket.set_value(contact, OscValue::Float(0.0));
            near(socket.compute_level(), 0.0);

            socket.set_value(contact, OscValue::Float(1.0));
            socket.set_value(&format!("{contact}_PointSeparation"), OscValue::Float(-1.0));
            near(socket.compute_level(), 0.0);
        }
    }

    #[test]
    fn sps3_socket_legacy_plug_estimates_and_caches_length_without_using_scale() {
        let mut socket = sps3(OldZoneType::Orf);
        socket.set_value("DepthRadius", OscValue::Float(0.2));
        socket.set_value("DepthOthers", OscValue::Float(0.5));
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.5));
        socket.set_value("DepthOthers_SenderLossyScaleZ", OscValue::Float(99.0));
        near(socket.compute_level(), 0.0);

        socket.set_value("DepthOthers", OscValue::Float(1.0));
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.2));
        near(socket.compute_level(), 0.5);

        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.1));
        near(socket.compute_level(), 0.75);

        socket.set_value("DepthOthers", OscValue::Float(0.0));
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(-1.0));
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.3));
        socket.set_value("DepthOthers", OscValue::Float(1.0));
        near(socket.compute_level(), 0.0);
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.15));
        near(socket.compute_level(), 0.5);
    }

    #[test]
    fn sps3_socket_legacy_length_refreshes_while_unsaturated_in_either_update_order() {
        for prox_first in [true, false] {
            let mut socket = sps3(OldZoneType::Orf);
            socket.set_value("DepthRadius", OscValue::Float(1.0));
            socket.set_value("DepthOthers", OscValue::Float(0.7));
            socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.7));
            if prox_first {
                socket.set_value("DepthOthers", OscValue::Float(0.8));
                socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.8));
            } else {
                socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.8));
                socket.set_value("DepthOthers", OscValue::Float(0.8));
            }
            socket.set_value("DepthOthers", OscValue::Float(1.0));
            socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.3));
            near(socket.compute_level(), 0.5);
        }
    }

    #[test]
    fn sps3_socket_handles_plug_larger_than_receiver_and_native_tag_toggle() {
        let mut socket = sps3(OldZoneType::Orf);
        socket.set_value("DepthRadius", OscValue::Float(0.1));
        socket.set_value("DepthOthers", OscValue::Float(0.5));
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(1.25));
        socket.set_value("DepthOthers_SenderLossyScaleZ", OscValue::Float(5000.0));

        socket.set_value("DepthOthers", OscValue::Float(1.0));
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.6));
        near(socket.compute_level(), 0.5);

        socket.set_value("DepthOthers_CollisionTag_SPS/Plug/private", OscValue::Int(1));
        socket.set_value("DepthOthers_SenderLossyScaleZ", OscValue::Float(0.8));
        near(socket.compute_level(), 0.25);

        socket.set_value("DepthOthers_CollisionTag_SPS/Plug/private", OscValue::Int(0));
        near(socket.compute_level(), 0.0);
    }

    #[test]
    fn sps3_touch_and_frot_do_not_require_close_companions() {
        let mut plug = sps3(OldZoneType::Pen);
        plug.set_value("TouchOthers", OscValue::Float(0.6));
        near(plug.compute_level(), 0.6);
        plug.set_value("TouchOthers", OscValue::Float(0.0));
        plug.set_value("FrotOthers", OscValue::Float(0.4));
        near(plug.compute_level(), 0.4);

        let mut socket = sps3(OldZoneType::Orf);
        socket.set_value("TouchSelf", OscValue::Float(0.7));
        near(socket.compute_level(), 0.7);

        let mut touch = sps3(OldZoneType::Touch);
        touch.set_value("Others", OscValue::Float(0.5));
        near(touch.compute_level(), 0.5);
    }

    #[test]
    fn sps3_native_velocity_gates_on_penetration_and_clears_on_exit() {
        for zone_type in [OldZoneType::Pen, OldZoneType::Orf] {
            let mut dev = sps3(zone_type);
            dev.set_value("LengthMult1", OscValue::Float(1.0));
            dev.set_value("LengthMult2", OscValue::Float(0.4));
            dev.set_value("DepthOthers", OscValue::Float(1.0));
            dev.set_value("DepthOthers_SenderLossyScaleZ", OscValue::Float(0.4));
            dev.set_value("DepthOthers_CollisionTag_SPS/Plug/_public", OscValue::Bool(true));
            dev.set_value("DepthOthers_SenderVelocityMagnitude", OscValue::Float(0.8));

            dev.set_value("DepthOthers_PointSeparation", OscValue::Float(0.6));
            assert_eq!(dev.to_event().velocity, 0.0);

            dev.set_value("DepthOthers_PointSeparation", OscValue::Float(0.2));
            near(dev.to_event().velocity, 2.0);

            dev.set_value("DepthOthers", OscValue::Float(0.0));
            assert_eq!(dev.to_event().velocity, 0.0);

            dev.set_value("DepthOthers", OscValue::Float(1.0));
            for bad in [-1.0, f32::NAN, f32::INFINITY, 0.0] {
                dev.set_value("DepthOthers_SenderVelocityMagnitude", OscValue::Float(bad));
                assert_eq!(dev.to_event().velocity, 0.0);
            }
        }
    }

    #[test]
    fn native_touch_velocity_scales_with_eye_height_and_supports_vector_and_proximity_speed_fallbacks() {
        let mut touch = sps3(OldZoneType::Touch);
        touch.set_value("Others", OscValue::Float(0.8));
        touch.set_value("Others_SenderVelocityMagnitude", OscValue::Float(0.4));
        near(touch.to_event().velocity, 2.0);

        touch.set_velocity_scale(1.5 / 0.75);
        near(touch.to_event().velocity, 4.0);

        touch.set_velocity_scale(1.5 / 3.0);
        near(touch.to_event().velocity, 1.0);

        touch.set_value("Others", OscValue::Float(0.0));
        assert_eq!(touch.to_event().velocity, 0.0);

        let mut vec_touch = sps3(OldZoneType::Touch);
        vec_touch.set_value("Others", OscValue::Float(0.5));
        vec_touch.set_value("Others_SenderVelocityX", OscValue::Float(0.3));
        vec_touch.set_value("Others_SenderVelocityY", OscValue::Float(0.4));
        vec_touch.set_value("Others_SenderVelocityZ", OscValue::Float(0.0));
        near(vec_touch.to_event().velocity, 0.5 * NATIVE_TOUCH_SPEED_SCALE);

        let mut ps_touch = sps3(OldZoneType::Touch);
        ps_touch.set_value("Others", OscValue::Float(0.5));
        ps_touch.set_value("Others_ProximitySpeed", OscValue::Float(-2.5));
        near(ps_touch.to_event().velocity, 2.5);
    }

    #[test]
    fn advanced_params_snapshot_exposes_all_vrchat_fields() {
        let mut socket = sps3(OldZoneType::Orf);
        socket.set_value("DepthOthers", OscValue::Float(1.0));
        socket.set_value("DepthOthers_SenderType", OscValue::Int(2));
        socket.set_value("DepthOthers_SenderLocalPositionX", OscValue::Float(0.01));
        socket.set_value("DepthOthers_SenderLocalPositionY", OscValue::Float(-0.02));
        socket.set_value("DepthOthers_SenderLocalPositionZ", OscValue::Float(0.15));
        socket.set_value("DepthOthers_SenderLossyScaleX", OscValue::Float(0.03));
        socket.set_value("DepthOthers_SenderLossyScaleY", OscValue::Float(0.03));
        socket.set_value("DepthOthers_SenderLossyScaleZ", OscValue::Float(0.25));
        socket.set_value("DepthOthers_SenderVelocityX", OscValue::Float(0.1));
        socket.set_value("DepthOthers_SenderVelocityY", OscValue::Float(0.2));
        socket.set_value("DepthOthers_SenderVelocityZ", OscValue::Float(0.3));
        socket.set_value("DepthOthers_SenderVelocityMagnitude", OscValue::Float(0.374));
        socket.set_value("DepthOthers_PointSeparation", OscValue::Float(0.1));
        socket.set_value("DepthOthers_ProximitySpeed", OscValue::Float(1.5));
        socket.set_value("DepthOthers_CollisionTag_SPS/Plug/_public", OscValue::Bool(true));
        socket.set_value("DepthOthers_CollisionTag_SPS/Plug/off", OscValue::Bool(false));

        let adv = socket.advanced_params("DepthOthers");
        assert_eq!(adv.sender_type, Some(SenderType::OtherAvatar));
        assert_eq!(adv.sender_local_position, Some([0.01, -0.02, 0.15]));
        assert_eq!(adv.sender_lossy_scale, Some([0.03, 0.03, 0.25]));
        assert_eq!(adv.sender_velocity, Some([0.1, 0.2, 0.3]));
        assert_eq!(adv.sender_velocity_magnitude, Some(0.374));
        assert_eq!(adv.point_separation, Some(0.1));
        assert_eq!(adv.proximity_speed, Some(1.5));
        assert_eq!(
            socket.matching_collision_tags("DepthOthers"),
            vec!["SPS/Plug/_public".to_string()]
        );
    }

    #[test]
    fn legacy_sps1_and_sps2_remain_fully_functional() {
        let mut pen = legacy(OldZoneType::Pen);
        pen.set_value("TouchSelf", OscValue::Float(0.8));
        pen.set_value("FrotOthers", OscValue::Float(0.4));
        assert_eq!(pen.compute_level(), 0.0, "Touch/Frot gated without Close");
        pen.set_value("TouchSelfClose", OscValue::Bool(true));
        near(pen.compute_level(), 0.8);
        pen.set_value("TouchSelfClose", OscValue::Bool(false));
        pen.set_value("FrotOthersClose", OscValue::Bool(true));
        near(pen.compute_level(), 0.4);
        pen.set_value("PenOthers", OscValue::Float(0.6));
        near(pen.compute_level(), 0.6);

        let mut orf_sps1 = legacy(OldZoneType::Orf);
        orf_sps1.set_value("PenOthers", OscValue::Float(0.7));
        near(orf_sps1.compute_level(), 0.7);
        orf_sps1.set_value("PenOthersClose", OscValue::Bool(false));
        near(orf_sps1.compute_level(), 0.0);
        orf_sps1.set_value("PenOthersClose", OscValue::Bool(true));
        near(orf_sps1.compute_level(), 0.7);

        let mut orf_sps2 = legacy(OldZoneType::Orf);
        orf_sps2.set_value("PenOthersNewRoot", OscValue::Float(0.5));
        orf_sps2.set_value("PenOthersNewTip", OscValue::Float(0.9));
        near(orf_sps2.compute_level(), 0.0);
        orf_sps2.set_value("PenOthersNewTip", OscValue::Float(1.0));
        orf_sps2.set_value("PenOthersNewRoot", OscValue::Float(0.7));
        near(orf_sps2.compute_level(), 0.25);
        orf_sps2.set_value("PenOthersNewRoot", OscValue::Float(1.0));
        near(orf_sps2.compute_level(), 1.0);

        let mut tps_pen = tps(OldZoneType::Pen);
        tps_pen.set_value("RootRoot", OscValue::Float(0.35));
        near(tps_pen.compute_level(), 0.35);

        let mut tps_orf = tps(OldZoneType::Orf);
        tps_orf.set_value("Depth_In", OscValue::Float(0.65));
        near(tps_orf.compute_level(), 0.65);

        let mut dgb = legacy(OldZoneType::DGB);
        dgb.set_value("Value", OscValue::Float(0.55));
        near(dgb.compute_level(), 0.55);
    }
}
