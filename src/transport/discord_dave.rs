/// Resampling helpers and honest readiness reporting for optional Discord Voice DAVE E2EE.
/// `is_ready()` intentionally returns `false` until real `songbird` + `davey` crates are
/// compiled behind `--features discord-dave` and pass a runtime probe.
pub struct DiscordDaveTransport;

impl DiscordDaveTransport {
    pub fn is_ready() -> bool {
        false
    }

    #[cfg(test)]
    pub fn downsample_48k_stereo_to_16k_mono(stereo_48k: &[i16]) -> Vec<i16> {
        let frames = stereo_48k.len() / 2;
        let mut out = Vec::with_capacity(frames / 3);
        let mut i = 0;
        while i + 2 < frames {
            let mut acc: i32 = 0;
            for k in 0..3 {
                let l = stereo_48k[(i + k) * 2] as i32;
                let r = stereo_48k[(i + k) * 2 + 1] as i32;
                acc += (l + r) / 2;
            }
            out.push((acc / 3) as i16);
            i += 3;
        }
        out
    }

    #[cfg(test)]
    pub fn upsample_24k_mono_to_48k_stereo(mono_24k: &[i16]) -> Vec<i16> {
        let mut out = Vec::with_capacity(mono_24k.len() * 4);
        for w in mono_24k.windows(2) {
            let a = w[0];
            let mid = ((w[0] as i32 + w[1] as i32) / 2) as i16;
            out.push(a);
            out.push(a);
            out.push(mid);
            out.push(mid);
        }
        if let Some(&last) = mono_24k.last() {
            out.push(last);
            out.push(last);
            out.push(last);
            out.push(last);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discord_dave_reports_false_without_real_runtime() {
        assert!(!DiscordDaveTransport::is_ready());
        assert_eq!(
            DiscordDaveTransport::downsample_48k_stereo_to_16k_mono(&[1000i16; 12]).len(),
            2
        );
        assert_eq!(
            DiscordDaveTransport::upsample_24k_mono_to_48k_stereo(&[1000i16; 4]).len(),
            16
        );
    }
}
