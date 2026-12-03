// Region of interest: a phone zoomed into the remote screen asks for just the part it
// shows, and the host codes that part at the phone's own size — sharp at any zoom, for
// the traffic of an unzoomed picture.
//
// A region is [x, y, w, h], fractions of the whole display. The viewer asks for one over
// the control stream ({"t":"region",...}); every frame coded from a region says which one
// in the H.264 stream itself (an SEI "user data unregistered" message before its first
// slice), because the control and video streams don't keep each other's order: a frame
// must be drawn where its own pixels belong, however late the answer to a zoom arrives.
// Decoders skip SEI they don't know.

/// The whole display.
pub const FULL: [f64; 4] = [0.0, 0.0, 1.0, 1.0];

/// Our SEI's UUID (no zero bytes: none of the payload needs emulation prevention).
const UUID: [u8; 16] = *b"ManyDesk-ROI-v1!";

/// A region the viewer asked for, made safe: inside the display, at least 1/16 of it
/// across (a deeper zoom is the viewer's to magnify), snapped to 1/1024.
pub fn sanitize(r: [f64; 4]) -> [f64; 4] {
    if r.iter().any(|v| !v.is_finite()) {
        return FULL;
    }
    let snap = |v: f64| (v * 1024.0).round() / 1024.0;
    let w = snap(r[2].clamp(1.0 / 16.0, 1.0));
    let h = snap(r[3].clamp(1.0 / 16.0, 1.0));
    let x = snap(r[0].clamp(0.0, 1.0 - w));
    let y = snap(r[1].clamp(0.0, 1.0 - h));
    [x, y, w, h]
}

/// The region in pixels of a `w`×`h` picture: (x, y, width, height), all even (NV12 and
/// I420 halve them), at least 16 each.
pub fn pixels(r: [f64; 4], w: usize, h: usize) -> (usize, usize, usize, usize) {
    let even = |v: f64| (v.max(0.0) as usize) & !1;
    let cw = even((r[2] * w as f64).round()).clamp(16.min(w & !1), w & !1);
    let ch = even((r[3] * h as f64).round()).clamp(16.min(h & !1), h & !1);
    let x = even(r[0] * w as f64).min((w - cw) & !1);
    let y = even(r[1] * h as f64).min((h - ch) & !1);
    (x, y, cw, ch)
}

/// The region a pixel rectangle of a `w`×`h` picture covers exactly (what a frame says).
pub fn of_pixels(p: (usize, usize, usize, usize), w: usize, h: usize) -> [f64; 4] {
    let (w, h) = (w.max(1) as f64, h.max(1) as f64);
    [p.0 as f64 / w, p.1 as f64 / h, p.2 as f64 / w, p.3 as f64 / h]
}

/// `au` (Annex-B) with the region message put in front of its first slice.
pub fn tag(au: &[u8], r: [f64; 4]) -> Vec<u8> {
    let text = format!("{:.6},{:.6},{:.6},{:.6}", r[0], r[1], r[2], r[3]);
    let size = UUID.len() + text.len();
    let mut sei = vec![0, 0, 0, 1, 6, 5, size as u8];
    sei.extend_from_slice(&UUID);
    sei.extend_from_slice(text.as_bytes());
    sei.push(0x80); // rbsp trailing bits
    // before the first slice (type 1 or 5), after any SPS/PPS
    let mut at = au.len();
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            let t = au[i + 3] & 0x1f;
            if t == 1 || t == 5 {
                at = if i > 0 && au[i - 1] == 0 { i - 1 } else { i };
                break;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(au.len() + sei.len());
    out.extend_from_slice(&au[..at]);
    out.extend_from_slice(&sei);
    out.extend_from_slice(&au[at..]);
    out
}

/// The region a frame says it shows (None: the whole display, or a host without regions).
pub fn read(au: &[u8]) -> Option<[f64; 4]> {
    for n in super::decode::nals(au) {
        // SEI, user data unregistered, ours
        if n.len() < 3 + UUID.len() || n[0] & 0x1f != 6 || n[1] != 5 {
            continue;
        }
        let size = n[2] as usize;
        let Some(text) = n.get(3..3 + size).and_then(|b| b.strip_prefix(&UUID[..])) else { continue };
        let Ok(text) = std::str::from_utf8(text) else { continue };
        let v: Vec<f64> = text.split(',').filter_map(|s| s.parse().ok()).collect();
        if let [x, y, w, h] = v[..] {
            let r = [x, y, w, h];
            if r.iter().all(|v| (0.0..=1.0).contains(v)) && w > 0.0 && h > 0.0 {
                return Some(r);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tagged_frame_says_its_region() {
        // SPS, PPS, IDR slice
        let au = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9, 9];
        let r = [0.25, 0.125, 0.5, 0.375];
        let t = tag(&au, r);
        assert_eq!(read(&t), Some(r));
        assert_eq!(read(&au), None);
        // the SEI went between the PPS and the slice; the rest is unchanged
        let types: Vec<u8> = super::super::decode::nals(&t).iter().map(|n| n[0] & 0x1f).collect();
        assert_eq!(types, vec![7, 8, 6, 5]);
        assert!(t.ends_with(&[0, 0, 1, 0x65, 9, 9, 9]));
        // a frame with only a slice
        let p = [0, 0, 0, 1, 0x41, 7, 7];
        assert_eq!(read(&tag(&p, FULL)), Some(FULL));
    }

    #[test]
    fn regions_stay_inside_and_even() {
        assert_eq!(sanitize([0.9, 0.9, 0.5, 0.5]), [0.5, 0.5, 0.5, 0.5]);
        assert_eq!(sanitize([f64::NAN, 0.0, 1.0, 1.0]), FULL);
        assert_eq!(sanitize([0.0, 0.0, 0.001, 2.0])[2], 1.0 / 16.0);
        let (x, y, w, h) = pixels([0.3333, 0.5, 0.3333, 0.25], 3024, 1964);
        assert!(x % 2 == 0 && y % 2 == 0 && w % 2 == 0 && h % 2 == 0);
        assert!(x + w <= 3024 && y + h <= 1964);
        assert_eq!(pixels(FULL, 3024, 1964), (0, 0, 3024, 1964));
        let back = of_pixels((x, y, w, h), 3024, 1964);
        assert!((back[2] - 0.3333).abs() < 0.001);
    }
}
