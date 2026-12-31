//! The two strokes share a 24-unit grid. Keep the specified rounding when
//! serializing the 18.75° legs so the mark is identical at every scale.
use crate::RgbColor;

#[must_use]
pub fn soopr_logo_svg(fg: RgbColor) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{}" stroke-width="2.75" stroke-linecap="round" stroke-linejoin="round">
<path d="M 6.20 3.50 L 9.323 12.70 L 12.446 3.50"/>
<path d="M 17.65 3.50 L 11.879 20.50"/>
</svg>
"#,
        fg.hex()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounded_v_and_parallel_slash() -> Result<(), String> {
        let svg = soopr_logo_svg(RgbColor { r: 1, g: 2, b: 3 });
        assert!(svg.contains(r#"viewBox="0 0 24 24" fill="none" stroke="#));
        assert!(svg.contains(r##"stroke="#010203" stroke-width="2.75" stroke-linecap="round" stroke-linejoin="round""##));
        let coords = svg
            .lines()
            .filter_map(|line| line.strip_prefix("<path d=\""))
            .flat_map(|line| line.trim_end_matches("\"/>").split_whitespace())
            .filter_map(|v| v.parse::<f64>().ok())
            .collect::<Vec<_>>();
        let &[a, y, b, vertex, c, top, d, start, e, end] = coords.as_slice() else {
            return Err("expected two legs and one slash".into());
        };
        let tilt = |dx: f64, dy: f64| dx.atan2(dy).to_degrees();
        let left = tilt(b - a, vertex - y);
        let right = tilt(c - b, vertex - top);
        let slash = tilt(d - e, end - start);
        assert!((left + right - 37.5).abs() < 0.05);
        for angle in [left, right, slash] {
            assert!((angle - 18.75).abs() < 0.05);
        }
        assert!((right - slash).abs() < 0.05 && end > vertex);
        Ok(())
    }
}
