//! Mochi's idle silhouette and Santa hat, ported from the canvas renderer.

use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Point, RadialGradient, Rect,
    SpreadMode, Transform,
};

use crate::{Canvas, agents::Activity, paint};

pub(crate) fn draw(
    frame: &mut Canvas,
    x: f32,
    y: f32,
    diameter: f32,
    outfit: bool,
    mini: Option<[u8; 3]>,
    activity: Activity,
) {
    let r = diameter * 0.30;
    let y = y + 0.06 * r;
    let rx = r * 1.14;
    let ry = r * 0.88;
    let mut shape = PathBuilder::new();
    for i in 0..72 {
        let (sin, cos) = (std::f32::consts::TAU * i as f32 / 72.0).sin_cos();
        let px = x + rx * cos.signum() * cos.abs().powf(2.0 / 2.7);
        let py = y + ry * sin.signum() * sin.abs().powf(2.0 / 2.7);
        if i == 0 {
            shape.move_to(px, py);
        } else {
            shape.line_to(px, py);
        }
    }
    shape.close();
    let Some(shape) = shape.finish() else { return };
    let mut body = paint(mini.unwrap_or([0xed, 0xed, 0xef]));
    if mini.is_none() {
        body.shader = LinearGradient::new(
            Point::from_xy(x + 0.7 * rx, y - 0.85 * ry),
            Point::from_xy(x - 0.8 * rx, y + 0.9 * ry),
            vec![
                stop(0.0, [0xed, 0xed, 0xef, 255]),
                stop(1.0, [0xc4, 0xc5, 0xca, 255]),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap_or(body.shader);
    }
    frame
        .pixels
        .fill_path(&shape, &body, FillRule::Winding, frame.transform, None);
    if mini.is_none() {
        let ([red, green, blue], alpha) = mood(activity);
        if alpha > 0
            && let Some(tint) = LinearGradient::new(
                Point::from_xy(x, y + ry),
                Point::from_xy(x, y - ry),
                vec![
                    stop(0.0, [red, green, blue, alpha]),
                    stop(1.0, [red, green, blue, 0]),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            )
        {
            let tint = Paint {
                shader: tint,
                ..Paint::default()
            };
            frame
                .pixels
                .fill_path(&shape, &tint, FillRule::Winding, frame.transform, None);
        }
        let shine_at = Point::from_xy(x + 0.34 * rx, y - 0.46 * ry);
        if let Some(shine) = RadialGradient::new(
            shine_at,
            0.0,
            shine_at,
            r * 0.42,
            vec![
                stop(0.0, [255, 255, 255, 140]),
                stop(1.0, [255, 255, 255, 0]),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            let shine = Paint {
                shader: shine,
                ..Paint::default()
            };
            frame
                .pixels
                .fill_path(&shape, &shine, FillRule::Winding, frame.transform, None);
        }
    }
    let dark = if mini.is_some() {
        [16, 19, 26]
    } else {
        [26, 20, 18]
    };
    let eye_scale = if mini.is_some() { 1.9 } else { 1.0 };
    let yaw = 0.37_f32;
    let pitch = -0.12_f32;
    let dx = yaw.sin() * pitch.cos() * rx;
    let dy = -pitch.sin() * ry;
    for sign in [-1.0, 1.0] {
        oval(
            frame,
            x + sign * dx,
            y + dy,
            r * 0.25 * eye_scale * yaw.cos(),
            r * 0.27 * eye_scale,
            dark,
        );
    }
    if outfit && mini.is_none() {
        santa(frame, x, y, r);
    }
}

pub(crate) fn mood(activity: Activity) -> ([u8; 3], u8) {
    match activity {
        Activity::Working => ([0x3b, 0x9e, 0xff], 132),
        Activity::Thinking => ([0x8b, 0x5c, 0xf6], 132),
        Activity::Waiting | Activity::Question => ([0xf5, 0xa5, 0x24], 143),
        Activity::RateLimit => ([0xef, 0x8c, 0x39], 143),
        Activity::Finished => ([0x34, 0xd4, 0x99], 64),
        Activity::Failed => ([0xf4, 0x50, 0x5e], 143),
        Activity::Idle => ([0xe6, 0xe9, 0xee], 0),
    }
}

fn stop(offset: f32, rgba: [u8; 4]) -> GradientStop {
    GradientStop::new(
        offset,
        Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]),
    )
}

fn oval(frame: &mut Canvas, cx: f32, cy: f32, width: f32, height: f32, color: [u8; 3]) {
    if let Some(path) = Rect::from_xywh(cx - width / 2.0, cy - height / 2.0, width, height)
        .and_then(PathBuilder::from_oval)
    {
        frame.pixels.fill_path(
            &path,
            &paint(color),
            FillRule::Winding,
            frame.transform,
            None,
        );
    }
}

fn santa(frame: &mut Canvas, x: f32, y: f32, r: f32) {
    let (rx, ry) = (1.14 * r, 0.88 * r);
    let edge = y - 0.52 * ry;
    let left = x - 0.93 * rx;
    let right = x + 0.93 * rx;
    let (peak_x, peak_y) = (x + 0.25 * rx, y - 1.67 * ry);
    let (tip_x, tip_y) = (x + 0.95 * rx, y - ry);
    let mut bag = PathBuilder::new();
    bag.move_to(left, edge);
    bag.cubic_to(
        left - 0.05 * rx,
        edge - 0.7 * ry,
        peak_x - 0.55 * rx,
        peak_y - 0.05 * ry,
        peak_x,
        peak_y,
    );
    bag.quad_to(tip_x - 0.05 * rx, peak_y - 0.02 * ry, tip_x, tip_y);
    bag.quad_to(
        tip_x - 0.12 * rx,
        tip_y - 0.22 * ry,
        peak_x + 0.18 * rx,
        peak_y + 0.32 * ry,
    );
    bag.cubic_to(
        right + 0.05 * rx,
        peak_y + 0.45 * ry,
        right + 0.08 * rx,
        edge - 0.35 * ry,
        right,
        edge,
    );
    bag.quad_to(x, edge + 0.3 * ry, left, edge);
    bag.close();
    if let Some(bag) = bag.finish() {
        let mut red = paint([229, 57, 53]);
        red.shader = LinearGradient::new(
            Point::from_xy(x - 0.6 * rx, y - 1.6 * ry),
            Point::from_xy(x + 0.7 * rx, y - 0.3 * ry),
            vec![
                stop(0.0, [255, 107, 107, 255]),
                stop(0.55, [229, 57, 53, 255]),
                stop(1.0, [183, 28, 28, 255]),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap_or(red.shader);
        frame
            .pixels
            .fill_path(&bag, &red, FillRule::Winding, frame.transform, None);
    }
    // Short overlapping circles give the fur band the original soft edge.
    for i in 0..=16 {
        let t = i as f32 / 16.0;
        let px = left + (right - left) * t;
        let py = edge + 0.6 * ry * t * (1.0 - t);
        oval(frame, px, py, r * 0.28, r * 0.29, [245, 244, 241]);
    }
    oval(
        frame,
        tip_x,
        tip_y + 0.04 * r,
        r * 0.44,
        r * 0.44,
        [247, 247, 243],
    );
}
