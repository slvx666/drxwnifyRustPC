//! The second output: a virtual audio cable (or any other device) that gets the same mix as the speakers, but with
//! its own loudness, equaliser and distortion, independent of the app's volume slider. So the headphones can play
//! quietly while the cable carries the track as loud as the 0 dBFS ceiling allows.

use crate::dsp::{EqProfile, Equalizer};
use crate::mixer::RATE;

/// What the cable's copy of the mix goes through: equaliser, distortion, gain, then a hard clip at full scale.
pub struct CableFx {
    pub eq: Option<Equalizer>,
    /// 0 = no distortion; up to 1 = heavy.
    pub drive: f32,
    /// Linear gain (the slider is in dB, up to +40).
    pub gain: f32,
}

impl Default for CableFx {
    fn default() -> Self {
        Self {
            eq: None,
            drive: 0.0,
            gain: 1.0,
        }
    }
}

impl CableFx {
    pub fn new(eq: Option<&EqProfile>, drive: f32, gain_db: f32) -> Self {
        let eq = eq
            .filter(|p| p.preamp_db != 0.0 || p.bands.iter().any(|b| b.enabled && b.gain_db != 0.0))
            .map(|p| Equalizer::new(p, RATE).unlimited());
        Self {
            eq,
            drive: drive.clamp(0.0, 1.0),
            gain: 10f32.powf(gain_db.clamp(-60.0, 40.0) / 20.0),
        }
    }

    pub fn process(&mut self, samples: &mut [f32]) {
        if let Some(e) = self.eq.as_mut() {
            e.process(samples);
        }
        if self.drive > 0.0 {
            // tanh waveshaper: the louder the drive, the earlier it saturates; normalised so full scale stays 1.
            let k = 1.0 + self.drive * 24.0;
            let norm = k.tanh().recip();
            for s in samples.iter_mut() {
                *s = (*s * k).tanh() * norm;
            }
        }
        let g = self.gain;
        for s in samples.iter_mut() {
            *s = ceiling(*s * g);
        }
    }
}

/// No soft ceiling: only the digital full-scale limit (the device cannot play more than ±1).
fn ceiling(x: f32) -> f32 {
    x.clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boost_stays_under_full_scale() {
        let mut fx = CableFx::new(None, 0.0, 24.0);
        let mut s = vec![0.5, -0.5, 1.0, -1.0];
        fx.process(&mut s);
        assert!(s.iter().all(|x| x.abs() <= 1.0));
        assert!(s[0] > 0.99, "a loud boost gets close to full scale: {}", s[0]);
    }

    #[test]
    fn flat_is_untouched() {
        let mut fx = CableFx::default();
        let mut s = vec![0.1, -0.2, 0.3, 0.4];
        let c = s.clone();
        fx.process(&mut s);
        assert_eq!(s, c);
    }

    #[test]
    fn distortion_adds_level_to_quiet_signal() {
        let mut fx = CableFx::new(None, 1.0, 0.0);
        let mut s = vec![0.05, 0.05];
        fx.process(&mut s);
        assert!(s[0] > 0.2);
    }
}
