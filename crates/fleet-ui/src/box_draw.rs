//! Geometric cell-sized rendering for Unicode Box Drawing (`U+2500..=U+257F`) and
//! Block Elements (`U+2580..=U+259F`) so TUIs (`btop`, `htop`, `tmux`, `systemctl status`)
//! join seamlessly across rows and columns with zero gaps.
//!
//! Powerline separators (`U+E0B0..=U+E0BF`) are drawn the same way, as anti-aliased shapes in the
//! shader that exactly fill the cell, so prompt segments meet without notches whatever the font.

use crate::layout::Rect;
use crate::renderer::DrawList;

#[derive(Copy, Clone, PartialEq, Eq)]
enum Line {
    None,
    Light,
    Heavy,
    Double,
}

/// Shader shape id (`mode == 3`) for a Powerline separator, or `None`.
pub fn powerline_shape(ch: char) -> Option<u32> {
    let cp = ch as u32;
    (0xE0B0..=0xE0BF).contains(&cp).then(|| cp - 0xE0B0 + 1)
}

/// Draw a Powerline separator filling `(x, y, cw, ch_h)`. Returns `false` if `ch` is not one.
pub fn draw_powerline(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    cw: f32,
    ch_h: f32,
    ch: char,
    color: [f32; 4],
) -> bool {
    let Some(shape) = powerline_shape(ch) else {
        return false;
    };
    dl.instances.push(crate::renderer::QuadInstance {
        pos: [x, y],
        size: [cw, ch_h],
        uv_pos: [0.0; 2],
        uv_size: [0.0; 2],
        color,
        mode: 3,
        radius: 0.0,
        border_w: (cw * 0.14).round().clamp(1.0, 2.5),
        shape,
    });
    true
}

/// Draw `ch` geometrically inside `(x, y, cw, ch_h)` if it is a supported box-drawing or block
/// character (`U+2500..=U+259F`). Returns `true` if handled, `false` to fall back to the font.
pub fn draw_box_or_block(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    cw: f32,
    ch_h: f32,
    ch: char,
    color: [f32; 4],
) -> bool {
    let cp = ch as u32;
    if !(0x2500..=0x259F).contains(&cp) {
        return false;
    }

    // 1. Block Elements (U+2580..=U+259F)
    if (0x2580..=0x259F).contains(&cp) {
        return draw_block(dl, x, y, cw, ch_h, ch, color);
    }

    // 2. Box Drawing (U+2500..=U+257F)
    let thin = (cw * 0.14).round().clamp(1.0, 2.5);
    let thick = (thin * 2.0).max(thin + 1.0);
    let mx = (x + cw * 0.5).floor();
    let my = (y + ch_h * 0.5).floor();

    // Dashed horizontal / vertical lines
    match ch {
        '┄' | '┅' | '┈' | '┉' | '╌' | '╍' => {
            let t = if matches!(ch, '┅' | '┉' | '╍') {
                thick
            } else {
                thin
            };
            let n = match ch {
                '╌' | '╍' => 2,
                '┄' | '┅' => 3,
                _ => 4,
            };
            let seg = cw / (n as f32 * 1.6);
            let step = cw / n as f32;
            for i in 0..n {
                dl.rect(
                    Rect {
                        x: x + i as f32 * step,
                        y: my - (t * 0.5).floor(),
                        w: seg.max(1.0),
                        h: t,
                    },
                    color,
                );
            }
            return true;
        }
        '┆' | '┇' | '┊' | '┋' | '╎' | '╏' => {
            let t = if matches!(ch, '┇' | '┋' | '╏') {
                thick
            } else {
                thin
            };
            let n = match ch {
                '╎' | '╏' => 2,
                '┆' | '┇' => 3,
                _ => 4,
            };
            let seg = ch_h / (n as f32 * 1.6);
            let step = ch_h / n as f32;
            for i in 0..n {
                dl.rect(
                    Rect {
                        x: mx - (t * 0.5).floor(),
                        y: y + i as f32 * step,
                        w: t,
                        h: seg.max(1.0),
                    },
                    color,
                );
            }
            return true;
        }
        // Rounded corners (drawn cleanly with crisp light arms + slight corner trim)
        '╭' => {
            draw_arms(
                dl,
                x,
                y,
                cw,
                ch_h,
                mx,
                my,
                thin,
                thick,
                Line::None,
                Line::Light,
                Line::None,
                Line::Light,
                color,
            );
            return true;
        }
        '╮' => {
            draw_arms(
                dl,
                x,
                y,
                cw,
                ch_h,
                mx,
                my,
                thin,
                thick,
                Line::None,
                Line::Light,
                Line::Light,
                Line::None,
                color,
            );
            return true;
        }
        '╯' => {
            draw_arms(
                dl,
                x,
                y,
                cw,
                ch_h,
                mx,
                my,
                thin,
                thick,
                Line::Light,
                Line::None,
                Line::Light,
                Line::None,
                color,
            );
            return true;
        }
        '╰' => {
            draw_arms(
                dl,
                x,
                y,
                cw,
                ch_h,
                mx,
                my,
                thin,
                thick,
                Line::Light,
                Line::None,
                Line::None,
                Line::Light,
                color,
            );
            return true;
        }
        _ => {}
    }

    let Some((up, down, left, right)) = box_arms(ch) else {
        return false;
    };
    draw_arms(
        dl, x, y, cw, ch_h, mx, my, thin, thick, up, down, left, right, color,
    );
    true
}

fn draw_block(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    cw: f32,
    ch_h: f32,
    ch: char,
    color: [f32; 4],
) -> bool {
    let half_w = cw * 0.5;
    let half_h = ch_h * 0.5;
    match ch {
        '▀' => dl.rect(
            Rect {
                x,
                y,
                w: cw,
                h: half_h,
            },
            color,
        ),
        '▁' => dl.rect(
            Rect {
                x,
                y: y + ch_h * 7.0 / 8.0,
                w: cw,
                h: ch_h / 8.0,
            },
            color,
        ),
        '▂' => dl.rect(
            Rect {
                x,
                y: y + ch_h * 6.0 / 8.0,
                w: cw,
                h: ch_h * 2.0 / 8.0,
            },
            color,
        ),
        '▃' => dl.rect(
            Rect {
                x,
                y: y + ch_h * 5.0 / 8.0,
                w: cw,
                h: ch_h * 3.0 / 8.0,
            },
            color,
        ),
        '▄' => dl.rect(
            Rect {
                x,
                y: y + half_h,
                w: cw,
                h: ch_h - half_h,
            },
            color,
        ),
        '▅' => dl.rect(
            Rect {
                x,
                y: y + ch_h * 3.0 / 8.0,
                w: cw,
                h: ch_h * 5.0 / 8.0,
            },
            color,
        ),
        '▆' => dl.rect(
            Rect {
                x,
                y: y + ch_h * 2.0 / 8.0,
                w: cw,
                h: ch_h * 6.0 / 8.0,
            },
            color,
        ),
        '▇' => dl.rect(
            Rect {
                x,
                y: y + ch_h / 8.0,
                w: cw,
                h: ch_h * 7.0 / 8.0,
            },
            color,
        ),
        '█' => dl.rect(
            Rect {
                x,
                y,
                w: cw,
                h: ch_h,
            },
            color,
        ),
        '▉' => dl.rect(
            Rect {
                x,
                y,
                w: cw * 7.0 / 8.0,
                h: ch_h,
            },
            color,
        ),
        '▊' => dl.rect(
            Rect {
                x,
                y,
                w: cw * 6.0 / 8.0,
                h: ch_h,
            },
            color,
        ),
        '▋' => dl.rect(
            Rect {
                x,
                y,
                w: cw * 5.0 / 8.0,
                h: ch_h,
            },
            color,
        ),
        '▌' => dl.rect(
            Rect {
                x,
                y,
                w: half_w,
                h: ch_h,
            },
            color,
        ),
        '▍' => dl.rect(
            Rect {
                x,
                y,
                w: cw * 3.0 / 8.0,
                h: ch_h,
            },
            color,
        ),
        '▎' => dl.rect(
            Rect {
                x,
                y,
                w: cw * 2.0 / 8.0,
                h: ch_h,
            },
            color,
        ),
        '▏' => dl.rect(
            Rect {
                x,
                y,
                w: (cw / 8.0).max(1.0),
                h: ch_h,
            },
            color,
        ),
        '▐' => dl.rect(
            Rect {
                x: x + half_w,
                y,
                w: cw - half_w,
                h: ch_h,
            },
            color,
        ),
        '░' => {
            let mut c = color;
            c[3] *= 0.25;
            dl.rect(
                Rect {
                    x,
                    y,
                    w: cw,
                    h: ch_h,
                },
                c,
            );
        }
        '▒' => {
            let mut c = color;
            c[3] *= 0.50;
            dl.rect(
                Rect {
                    x,
                    y,
                    w: cw,
                    h: ch_h,
                },
                c,
            );
        }
        '▓' => {
            let mut c = color;
            c[3] *= 0.75;
            dl.rect(
                Rect {
                    x,
                    y,
                    w: cw,
                    h: ch_h,
                },
                c,
            );
        }
        '▔' => dl.rect(
            Rect {
                x,
                y,
                w: cw,
                h: (ch_h / 8.0).max(1.0),
            },
            color,
        ),
        '▕' => {
            let w = (cw / 8.0).max(1.0);
            dl.rect(
                Rect {
                    x: x + cw - w,
                    y,
                    w,
                    h: ch_h,
                },
                color,
            );
        }
        // Quadrants U+2596..=U+259F (UL, UR, LL, LR)
        '▖' => dl.rect(
            Rect {
                x,
                y: y + half_h,
                w: half_w,
                h: ch_h - half_h,
            },
            color,
        ),
        '▗' => dl.rect(
            Rect {
                x: x + half_w,
                y: y + half_h,
                w: cw - half_w,
                h: ch_h - half_h,
            },
            color,
        ),
        '▘' => dl.rect(
            Rect {
                x,
                y,
                w: half_w,
                h: half_h,
            },
            color,
        ),
        '▙' => {
            dl.rect(
                Rect {
                    x,
                    y,
                    w: half_w,
                    h: ch_h,
                },
                color,
            );
            dl.rect(
                Rect {
                    x: x + half_w,
                    y: y + half_h,
                    w: cw - half_w,
                    h: ch_h - half_h,
                },
                color,
            );
        }
        '▚' => {
            dl.rect(
                Rect {
                    x,
                    y,
                    w: half_w,
                    h: half_h,
                },
                color,
            );
            dl.rect(
                Rect {
                    x: x + half_w,
                    y: y + half_h,
                    w: cw - half_w,
                    h: ch_h - half_h,
                },
                color,
            );
        }
        '▛' => {
            dl.rect(
                Rect {
                    x,
                    y,
                    w: cw,
                    h: half_h,
                },
                color,
            );
            dl.rect(
                Rect {
                    x,
                    y: y + half_h,
                    w: half_w,
                    h: ch_h - half_h,
                },
                color,
            );
        }
        '▜' => {
            dl.rect(
                Rect {
                    x,
                    y,
                    w: cw,
                    h: half_h,
                },
                color,
            );
            dl.rect(
                Rect {
                    x: x + half_w,
                    y: y + half_h,
                    w: cw - half_w,
                    h: ch_h - half_h,
                },
                color,
            );
        }
        '▝' => dl.rect(
            Rect {
                x: x + half_w,
                y,
                w: cw - half_w,
                h: half_h,
            },
            color,
        ),
        '▞' => {
            dl.rect(
                Rect {
                    x: x + half_w,
                    y,
                    w: cw - half_w,
                    h: half_h,
                },
                color,
            );
            dl.rect(
                Rect {
                    x,
                    y: y + half_h,
                    w: half_w,
                    h: ch_h - half_h,
                },
                color,
            );
        }
        '▟' => {
            dl.rect(
                Rect {
                    x,
                    y: y + half_h,
                    w: cw,
                    h: ch_h - half_h,
                },
                color,
            );
            dl.rect(
                Rect {
                    x: x + half_w,
                    y,
                    w: cw - half_w,
                    h: half_h,
                },
                color,
            );
        }
        _ => return false,
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn draw_arms(
    dl: &mut DrawList,
    x: f32,
    y: f32,
    cw: f32,
    ch_h: f32,
    mx: f32,
    my: f32,
    thin: f32,
    thick: f32,
    up: Line,
    down: Line,
    left: Line,
    right: Line,
    color: [f32; 4],
) {
    let gap = thin.max(1.5);
    let max_h = |a: Line, b: Line| match (a, b) {
        (Line::Heavy, _) | (_, Line::Heavy) => thick,
        (Line::Double, _) | (_, Line::Double) => thin + gap * 2.0,
        _ => thin,
    };
    let vw = max_h(up, down);
    let hh = max_h(left, right);
    let half_vw = (vw * 0.5).floor();
    let half_hh = (hh * 0.5).floor();

    // Vertical arms
    match up {
        Line::None => {}
        Line::Light | Line::Heavy => {
            let t = if up == Line::Heavy { thick } else { thin };
            let half = (t * 0.5).floor();
            let end_y = my + (hh - half_hh);
            dl.rect(
                Rect {
                    x: mx - half,
                    y,
                    w: t,
                    h: (end_y - y).max(1.0),
                },
                color,
            );
        }
        Line::Double => {
            let off = gap;
            let end_y = my
                + if left == Line::Double || right == Line::Double {
                    off
                } else {
                    thin * 0.5
                };
            dl.rect(
                Rect {
                    x: mx - off - thin * 0.5,
                    y,
                    w: thin,
                    h: (end_y - y).max(1.0),
                },
                color,
            );
            dl.rect(
                Rect {
                    x: mx + off - thin * 0.5,
                    y,
                    w: thin,
                    h: (end_y - y).max(1.0),
                },
                color,
            );
        }
    }
    match down {
        Line::None => {}
        Line::Light | Line::Heavy => {
            let t = if down == Line::Heavy { thick } else { thin };
            let half = (t * 0.5).floor();
            let start_y = my - half_hh;
            dl.rect(
                Rect {
                    x: mx - half,
                    y: start_y,
                    w: t,
                    h: (y + ch_h - start_y).max(1.0),
                },
                color,
            );
        }
        Line::Double => {
            let off = gap;
            let start_y = my
                - if left == Line::Double || right == Line::Double {
                    off
                } else {
                    thin * 0.5
                };
            dl.rect(
                Rect {
                    x: mx - off - thin * 0.5,
                    y: start_y,
                    w: thin,
                    h: (y + ch_h - start_y).max(1.0),
                },
                color,
            );
            dl.rect(
                Rect {
                    x: mx + off - thin * 0.5,
                    y: start_y,
                    w: thin,
                    h: (y + ch_h - start_y).max(1.0),
                },
                color,
            );
        }
    }

    // Horizontal arms
    match left {
        Line::None => {}
        Line::Light | Line::Heavy => {
            let t = if left == Line::Heavy { thick } else { thin };
            let half = (t * 0.5).floor();
            let end_x = mx + (vw - half_vw);
            dl.rect(
                Rect {
                    x,
                    y: my - half,
                    w: (end_x - x).max(1.0),
                    h: t,
                },
                color,
            );
        }
        Line::Double => {
            let off = gap;
            let end_x = mx
                + if up == Line::Double || down == Line::Double {
                    off
                } else {
                    thin * 0.5
                };
            dl.rect(
                Rect {
                    x,
                    y: my - off - thin * 0.5,
                    w: (end_x - x).max(1.0),
                    h: thin,
                },
                color,
            );
            dl.rect(
                Rect {
                    x,
                    y: my + off - thin * 0.5,
                    w: (end_x - x).max(1.0),
                    h: thin,
                },
                color,
            );
        }
    }
    match right {
        Line::None => {}
        Line::Light | Line::Heavy => {
            let t = if right == Line::Heavy { thick } else { thin };
            let half = (t * 0.5).floor();
            let start_x = mx - half_vw;
            dl.rect(
                Rect {
                    x: start_x,
                    y: my - half,
                    w: (x + cw - start_x).max(1.0),
                    h: t,
                },
                color,
            );
        }
        Line::Double => {
            let off = gap;
            let start_x = mx
                - if up == Line::Double || down == Line::Double {
                    off
                } else {
                    thin * 0.5
                };
            dl.rect(
                Rect {
                    x: start_x,
                    y: my - off - thin * 0.5,
                    w: (x + cw - start_x).max(1.0),
                    h: thin,
                },
                color,
            );
            dl.rect(
                Rect {
                    x: start_x,
                    y: my + off - thin * 0.5,
                    w: (x + cw - start_x).max(1.0),
                    h: thin,
                },
                color,
            );
        }
    }
}

fn box_arms(ch: char) -> Option<(Line, Line, Line, Line)> {
    use Line::{Double as D, Heavy as H, Light as L, None as N};
    // (up, down, left, right)
    let v = match ch {
        '─' => (N, N, L, L),
        '━' => (N, N, H, H),
        '│' => (L, L, N, N),
        '┃' => (H, H, N, N),
        '┌' => (N, L, N, L),
        '┍' => (N, L, N, H),
        '┎' => (N, H, N, L),
        '┏' => (N, H, N, H),
        '┐' => (N, L, L, N),
        '┑' => (N, L, H, N),
        '┒' => (N, H, L, N),
        '┓' => (N, H, H, N),
        '└' => (L, N, N, L),
        '┕' => (L, N, N, H),
        '┖' => (H, N, N, L),
        '┗' => (H, N, N, H),
        '┘' => (L, N, L, N),
        '┙' => (L, N, H, N),
        '┚' => (H, N, L, N),
        '┛' => (H, N, H, N),
        '├' => (L, L, N, L),
        '┝' => (L, L, N, H),
        '┞' => (H, L, N, L),
        '┟' => (L, H, N, L),
        '┠' => (H, H, N, L),
        '┡' => (H, L, N, H),
        '┢' => (L, H, N, H),
        '┣' => (H, H, N, H),
        '┤' => (L, L, L, N),
        '┥' => (L, L, H, N),
        '┦' => (H, L, L, N),
        '┧' => (L, H, L, N),
        '┨' => (H, H, L, N),
        '┩' => (H, L, H, N),
        '┪' => (L, H, H, N),
        '┫' => (H, H, H, N),
        '┬' => (N, L, L, L),
        '┭' => (N, L, H, L),
        '┮' => (N, L, L, H),
        '┯' => (N, L, H, H),
        '┰' => (N, H, L, L),
        '┱' => (N, H, H, L),
        '┲' => (N, H, L, H),
        '┳' => (N, H, H, H),
        '┴' => (L, N, L, L),
        '┵' => (L, N, H, L),
        '┶' => (L, N, L, H),
        '┷' => (L, N, H, H),
        '┸' => (H, N, L, L),
        '┹' => (H, N, H, L),
        '┺' => (H, N, L, H),
        '┻' => (H, N, H, H),
        '┼' => (L, L, L, L),
        '┽' => (L, L, H, L),
        '┾' => (L, L, L, H),
        '┿' => (L, L, H, H),
        '╀' => (H, L, L, L),
        '╁' => (L, H, L, L),
        '╂' => (H, H, L, L),
        '╃' => (H, L, H, L),
        '╄' => (H, L, L, H),
        '╅' => (L, H, H, L),
        '╆' => (L, H, L, H),
        '╇' => (H, L, H, H),
        '╈' => (L, H, H, H),
        '╉' => (H, H, H, L),
        '╊' => (H, H, L, H),
        '╋' => (H, H, H, H),
        '═' => (N, N, D, D),
        '║' => (D, D, N, N),
        '╒' => (N, L, N, D),
        '╓' => (N, D, N, L),
        '╔' => (N, D, N, D),
        '╕' => (N, L, D, N),
        '╖' => (N, D, L, N),
        '╗' => (N, D, D, N),
        '╘' => (L, N, N, D),
        '╙' => (D, N, N, L),
        '╚' => (D, N, N, D),
        '╛' => (L, N, D, N),
        '╜' => (D, N, L, N),
        '╝' => (D, N, D, N),
        '╞' => (L, L, N, D),
        '╟' => (D, D, N, L),
        '╠' => (D, D, N, D),
        '╡' => (L, L, D, N),
        '╢' => (D, D, L, N),
        '╣' => (D, D, D, N),
        '╤' => (N, L, D, D),
        '╥' => (N, D, L, L),
        '╦' => (N, D, D, D),
        '╧' => (L, N, D, D),
        '╨' => (D, N, L, L),
        '╩' => (D, N, D, D),
        '╪' => (L, L, D, D),
        '╫' => (D, D, L, L),
        '╬' => (D, D, D, D),
        '╴' => (N, N, L, N),
        '╵' => (L, N, N, N),
        '╶' => (N, N, N, L),
        '╷' => (N, L, N, N),
        '╸' => (N, N, H, N),
        '╹' => (H, N, N, N),
        '╺' => (N, N, N, H),
        '╻' => (N, H, N, N),
        '╼' => (N, N, L, H),
        '╽' => (L, H, N, N),
        '╾' => (N, N, H, L),
        '╿' => (H, L, N, N),
        _ => return None,
    };
    Some(v)
}
