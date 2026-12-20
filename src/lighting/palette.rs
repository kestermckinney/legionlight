//! App-driven playback of live effects (custom palette, random blend and cycle)
//! using the experimentally verified standard LampArray path. Frames never write CB
//! profiles. The saved profile holds a steady fallback colour.
use std::{thread, time::{Duration, Instant, SystemTime, UNIX_EPOCH}};
use super::{hid, protocol};
use crate::model::{Effect, LightingState, Rgb};

pub fn palette_period(speed: u8) -> Duration {
    Duration::from_secs(match speed { 1 => 3, 3 => 1, _ => 2 })
}

/// Smoothly fade each entry up/down, changing hue at darkness to avoid a flash.
pub fn frame(state: &LightingState, elapsed: Duration) -> [u8; 10] {
    let period = palette_period(state.effect_speed).as_secs_f64();
    let position = elapsed.as_secs_f64() / period;
    let index = position.floor() as usize % state.palette.len();
    let colour = state.palette[index];
    let intensity = (std::f64::consts::PI * position.fract()).sin().powi(2)
        * f64::from(state.brightness) / 9.0;
    let scale = |channel: u8| (f64::from(channel)*intensity).round().clamp(0.,255.) as u8;
    [5,1,0,0,0,0,scale(colour.r),scale(colour.g),scale(colour.b),1]
}

/// Random blend: every step moves each of R, G and B one unit toward a randomly
/// chosen target colour, then picks a new target once it is reached.
pub struct Blend {
    current: Rgb,
    target: Rgb,
    seed: u64,
}
impl Blend {
    pub fn new(start: Rgb, seed: u64) -> Self {
        let mut blend = Self { current: start, target: start, seed: seed | 1 };
        blend.target = blend.random_colour();
        blend
    }
    pub fn current(&self) -> Rgb { self.current }
    pub fn target(&self) -> Rgb { self.target }
    fn next_random(&mut self) -> u64 {
        // xorshift64: plenty for picking colours.
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        self.seed
    }
    /// A vivid colour: random hue, high saturation, full value.
    fn random_colour(&mut self) -> Rgb {
        let hue = (self.next_random() % 3600) as f64 / 10.0;
        let saturation = 0.6 + (self.next_random() % 401) as f64 / 1000.0;
        hsv_colour(hue, saturation)
    }
    /// Advance one step and return the new colour.
    pub fn step(&mut self) -> Rgb {
        if self.current == self.target {
            self.target = self.random_colour();
        }
        let toward = |from: u8, to: u8| if from < to { from + 1 } else if from > to { from - 1 } else { from };
        self.current = Rgb::new(toward(self.current.r, self.target.r),
            toward(self.current.g, self.target.g), toward(self.current.b, self.target.b));
        self.current
    }
}

/// Convert a full-value HSV colour to RGB without perceptual correction.
fn hsv_colour(hue: f64, saturation: f64) -> Rgb {
    let chroma = saturation;
    let x = chroma * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let (r, g, b) = match (hue / 60.0) as u32 {
        0 => (chroma, x, 0.0), 1 => (x, chroma, 0.0), 2 => (0.0, chroma, x),
        3 => (0.0, x, chroma), 4 => (x, 0.0, chroma), _ => (chroma, 0.0, x),
    };
    let m = 1.0 - chroma;
    let byte = |v: f64| ((v + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    Rgb::new(byte(r), byte(g), byte(b))
}

const CYCLE_STEPS: u32 = 360;

/// A linear red-to-red spectrum sweep, mapped directly from elapsed time so
/// HID and polling delays cannot stretch the selected full-cycle duration.
struct Cycle {
    period: Duration,
}
impl Cycle {
    fn new(duration_secs: u16) -> Self {
        Self { period: Duration::from_secs(u64::from(duration_secs)) }
    }
    fn colour_at(&self, elapsed: Duration) -> Rgb {
        let position = elapsed.as_secs_f64() / self.period.as_secs_f64();
        let hue = (position * CYCLE_STEPS as f64) % CYCLE_STEPS as f64;
        hsv_colour(hue, 1.0)
    }
}

/// Nominal frame delay for 1° hue divisions; colour lookup uses elapsed time.
fn cycle_interval(duration_secs: u16) -> Duration {
    Duration::from_secs(u64::from(duration_secs)) / CYCLE_STEPS
}

/// One LampArray frame of `colour` at the profile's brightness.
pub fn colour_frame(colour: Rgb, brightness: u8) -> [u8; 10] {
    let intensity = f64::from(brightness) / 9.0;
    let scale = |channel: u8| (f64::from(channel)*intensity).round().clamp(0.,255.) as u8;
    [5,1,0,0,0,0,scale(colour.r),scale(colour.g),scale(colour.b),1]
}

fn seed() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0x9E37_79B9_7F4A_7C15)
}

enum Playback {
    Palette,
    Blend(Blend),
    Cycle(Cycle),
}

pub struct Session {
    vendor: hid::Device,
    lamp: hid::Device,
    state: LightingState,
    started: Instant,
    last_poll: Instant,
    selected_at_start: u8,
    restore_profile: u8,
    restore_brightness: u8,
    armed: bool,
    playback: Playback,
    pub interval: Duration,
}
impl Session {
    pub fn begin(state: LightingState) -> Result<Self,String> {
        state.validate()?;
        if !state.is_live() {
            return Err("Live playback needs an enabled custom palette, random blend or cycle".into());
        }
        let vendor=hid::Device::open_for_write(hid::lighting_node().map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
        vendor.ensure_lighting().map_err(|e|e.to_string())?;
        let lamp=hid::Device::open_for_write(hid::lamparray_node().map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
        if !lamp.is_lamparray() { return Err("Expected keyboard LampArray interface".into()); }
        let attributes=lamp.get_feature(1,23).map_err(|e|e.to_string())?;
        if attributes.len()!=23 || attributes[0]!=1 || u16::from_le_bytes([attributes[1],attributes[2]])!=1 {
            return Err("Expected one programmable keyboard lamp".into());
        }
        let minimum=Duration::from_micros(u32::from_le_bytes(attributes[19..23].try_into().unwrap()) as u64);
        let (playback,interval)=match state.effect {
            Effect::RandomBlend => (Playback::Blend(Blend::new(state.zones[0],seed())),
                minimum.max(Duration::from_millis(u64::from(state.blend_interval_ms)))),
            Effect::Cycle => (Playback::Cycle(Cycle::new(state.cycle_duration_secs)),
                minimum.max(cycle_interval(state.cycle_duration_secs))),
            _ => (Playback::Palette,minimum.max(Duration::from_millis(50))),
        };
        let mut session=Self { vendor,lamp, restore_profile:state.profile.unwrap_or(1),
            restore_brightness:state.brightness,state,started:Instant::now(),last_poll:Instant::now(),
            selected_at_start:0,armed:false,playback,interval };
        session.armed=true; // Any error from this point must release both control paths.
        session.vendor.send(&vendor_packet(0xAA,&[0,0])).map_err(|e|e.to_string())?;
        thread::sleep(Duration::from_millis(150));
        session.lamp.send(&[6,0]).map_err(|e|e.to_string())?;
        thread::sleep(Duration::from_millis(50));
        session.selected_at_start=session.query_profile()?;
        session.started=Instant::now();
        let first=session.next_frame();
        session.lamp.send(&first).map_err(|e|e.to_string())?;
        Ok(session)
    }
    /// The live effect being played.
    pub fn state(&self) -> &LightingState { &self.state }
    fn next_frame(&mut self) -> [u8; 10] {
        match &mut self.playback {
            Playback::Blend(blend) => colour_frame(blend.step(), self.state.brightness),
            Playback::Cycle(cycle) => colour_frame(cycle.colour_at(self.started.elapsed()), self.state.brightness),
            Playback::Palette => frame(&self.state, self.started.elapsed()),
        }
    }
    fn query_profile(&self) -> Result<u8,String> {
        self.vendor.send(&vendor_packet(0xCA,&[0])).map_err(|e|e.to_string())?;
        thread::sleep(Duration::from_millis(50));
        let data=self.vendor.get_feature(7,960).map_err(|e|e.to_string())?;
        if data.len()<5 || data[..2]!=[7,0xCA] { return Err("Unexpected profile query reply".into()); }
        Ok(data[4])
    }
    /// Returns false when the firmware hotkey changes the selected native profile.
    pub fn tick(&mut self) -> Result<bool,String> {
        if self.last_poll.elapsed()>=Duration::from_millis(500) {
            let current=self.query_profile()?;
            self.last_poll=Instant::now();
            if current<=3 && current!=self.selected_at_start {
                if current==0 { self.restore_brightness=0; }
                else { self.restore_profile=current; }
                return Ok(false);
            }
        }
        let next=self.next_frame();
        self.lamp.send(&next).map_err(|e|e.to_string())?;
        Ok(true)
    }
    pub fn finish(&mut self) -> Result<(),String> {
        if !self.armed { return Ok(()); }
        let mut errors=Vec::new();
        // Attempt every restoration step even if a device disappears midway.
        if let Err(e)=self.lamp.send(&[6,1]) { errors.push(e.to_string()); }
        for packet in [vendor_packet(0xAA,&[1,0]),vendor_packet(0xC8,&[self.restore_profile]),
            vendor_packet(0xCE,&[self.restore_brightness]),vendor_packet(0xD0,&[0xDC,self.restore_profile])] {
            if let Err(e)=self.vendor.send(&packet) { errors.push(e.to_string()); }
            thread::sleep(protocol::REPORT_SPACING);
        }
        self.armed=false;
        if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if let Err(e)=self.finish() { eprintln!("Legion Light: restoring LampArray control failed: {e}"); }
    }
}
fn vendor_packet(command:u8,payload:&[u8])->[u8;960] {
    let mut out=[0;960];out[0]=7;out[1]=command;
    out[2..4].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    out[4..4+payload.len()].copy_from_slice(payload);out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Rgb;
    fn state()->LightingState {
        let mut s=LightingState::uniform(Rgb::WHITE).brightness(9);
        s.effect=Effect::CustomCycle;
        s.palette=vec![Rgb::new(255,0,0),Rgb::new(0,255,0),Rgb::new(0,0,255),Rgb::WHITE];s
    }
    #[test]
    fn random_blend_moves_each_channel_by_at_most_one_and_reaches_its_targets() {
        let mut blend=Blend::new(Rgb::new(10,200,30),42);
        let mut previous=blend.current();
        let mut targets_reached=0;
        for _ in 0..5000 {
            let target=blend.target();
            let next=blend.step();
            for (a,b) in [(previous.r,next.r),(previous.g,next.g),(previous.b,next.b)] {
                assert!(a.abs_diff(b)<=1);
            }
            if next==target { targets_reached+=1; }
            previous=next;
        }
        assert!(targets_reached>=5, "only reached {targets_reached} targets");
    }
    #[test]
    fn cycle_maps_elapsed_time_linearly_and_wraps_to_red() {
        let cycle = Cycle::new(20);
        for (hue, expected) in [
            (0u32, Rgb::new(255, 0, 0)),
            (30, Rgb::new(255, 128, 0)),
            (60, Rgb::new(255, 255, 0)),
            (120, Rgb::new(0, 255, 0)),
            (180, Rgb::new(0, 255, 255)),
            (240, Rgb::new(0, 0, 255)),
            (300, Rgb::new(255, 0, 255)),
        ] {
            let elapsed = Duration::from_secs_f64(20.0 * f64::from(hue) / CYCLE_STEPS as f64);
            assert_eq!(cycle.colour_at(elapsed), expected, "unexpected colour at hue {hue}");
        }
        assert_eq!(cycle.colour_at(Duration::from_secs(20)), Rgb::new(255, 0, 0));
        assert_eq!(cycle.colour_at(Duration::from_secs(40)), Rgb::new(255, 0, 0));
    }
    #[test]
    fn cycle_interval_is_adapted_to_the_full_cycle_duration() {
        for (seconds, nanos) in [(10, 27_777_777), (20, 55_555_555),
            (30, 83_333_333), (60, 166_666_666)] {
            assert_eq!(cycle_interval(seconds), Duration::from_nanos(nanos));
        }
    }
    #[test]
    fn colour_frames_scale_with_brightness() {
        assert_eq!(colour_frame(Rgb::new(90,180,255),9),[5,1,0,0,0,0,90,180,255,1]);
        assert_eq!(&colour_frame(Rgb::new(90,180,255),3)[6..9],&[30,60,85]);
    }
    #[test]
    fn every_colour_is_sent_and_the_palette_wraps() {
        let s=state();
        for (i,c) in s.palette.iter().chain(s.palette.iter().take(1)).enumerate() {
            let f=frame(&s,Duration::from_secs(i as u64*2+1));
            assert_eq!(f,[5,1,0,0,0,0,c.r,c.g,c.b,1]);
        }
    }
    #[test]
    fn colour_changes_happen_in_darkness_and_brightness_scales_rgb() {
        let mut s=state();
        assert_eq!(&frame(&s,Duration::ZERO)[6..9],&[0,0,0]);
        assert_eq!(&frame(&s,Duration::from_secs(2))[6..9],&[0,0,0]);
        s.brightness=3;
        assert_eq!(&frame(&s,Duration::from_secs(1))[6..9],&[85,0,0]);
        assert_eq!(palette_period(1),Duration::from_secs(3));
        assert_eq!(palette_period(3),Duration::from_secs(1));
    }
}
