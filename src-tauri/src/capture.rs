//! The eyes and the loop: grab the primary monitor, ask Claude for one action, carry it out, look again.

use crate::{
    cli_bridge::{Action, Claude, Model, Shape},
    control::{self, Halt, Phase, Run, Speed, Target, Yes},
    overlay,
};
use jpeg_encoder::{ColorType, Encoder};
use std::{ptr::null_mut, slice};
use tauri::AppHandle;
use windows::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{
        BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HALFTONE,
        ReleaseDC, SRCCOPY, SelectObject, SetStretchBltMode, StretchBlt,
    },
    System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
};

/// A screenshot of the primary monitor. It lives only in memory.
pub struct Shot {
    pub jpeg: Vec<u8>,
    pub w: i32,
    pub h: i32,
    screen: (i32, i32),
}

impl Shot {
    pub fn take() -> Result<Self, String> {
        let screen = control::screen();
        let (w, h) = fit(screen).ok_or("No monitor found")?;
        let mut jpeg = Vec::new();
        let drawn = unsafe {
            let source = GetDC(None);
            let memory = CreateCompatibleDC(Some(source));
            let mut info = BITMAPINFO::default();
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top row first
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            };
            let mut pixels = null_mut();
            let drawn = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut pixels, None, 0).map(|bitmap| {
                let before = SelectObject(memory, bitmap.into());
                // HALFTONE averages the pixels it drops, which keeps small text readable.
                SetStretchBltMode(memory, HALFTONE);
                let drawn = StretchBlt(memory, 0, 0, w, h, Some(source), 0, 0, screen.0, screen.1, SRCCOPY).as_bool();
                if drawn {
                    let bgra = slice::from_raw_parts(pixels as *const u8, (w * h * 4) as usize);
                    let encoded = Encoder::new(&mut jpeg, 80).encode(bgra, w as u16, h as u16, ColorType::Bgra);
                    encoded.expect("writing to memory cannot fail");
                }
                SelectObject(memory, before);
                let _ = DeleteObject(bitmap.into());
                drawn
            });
            let _ = DeleteDC(memory);
            ReleaseDC(None, source);
            drawn
        };
        match drawn {
            Ok(true) => Ok(Shot { jpeg, w, h, screen }),
            _ => Err("Windows won't show me the screen. It may be locked or showing an admin prompt.".into()),
        }
    }

    /// A screenshot pixel's centre, in physical screen pixels.
    pub fn to_screen(&self, x: i32, y: i32) -> POINT {
        let scale = |v: i32, screen: i32, shot: i32| (2 * v + 1) * screen / (2 * shot);
        POINT { x: scale(x, self.screen.0, self.w), y: scale(y, self.screen.1, self.h) }
    }
}

/// The largest size in proportion that no Claude model shrinks before looking: 1568 px a side and 1568 tiles of
/// 28x28. If Claude looked at a smaller copy than we sent, every coordinate it gives would be off.
fn fit((w, h): (i32, i32)) -> Option<(i32, i32)> {
    let tiles = |px: i32| (px + 27) / 28;
    let sizes = (1..=w).rev().map(|x| (x, (h * x + w / 2) / w));
    sizes.into_iter().find(|&(x, y)| y > 0 && tiles(x).max(tiles(y)) <= 56 && tiles(x) * tiles(y) <= 1568)
}

/// Runs a task to its end. Returns Claude's summary, None if the user stopped it, or why it could not go on.
pub fn drive(app: &AppHandle, run: &Run, task: &str, model: Model, speed: impl Fn() -> Speed, step_limit: impl Fn() -> u32) -> Result<Option<String>, String> {
    // For the accessibility lookup in control.rs. This thread is new, so COM cannot be up in another mode.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let (mut claude, leash) = Claude::start(run.guide, model)?;
    run.hold_leash(leash);

    let mut brief = format!("Task: {task}");
    let mut log: Vec<String> = vec![];
    let mut approved: Option<Yes> = None;
    let mut typed = String::new();
    let mut steps = 0;

    while let Some((epoch, redirects)) = run.ready() {
        for instruction in redirects {
            brief += &format!("\nThe user has since redirected you, which replaces whatever it conflicts with: {instruction}");
            log.push(format!("The user redirected you: {instruction}"));
        }
        let mut doing = String::new();
        let mut step = || -> Result<Option<String>, Halt> {
            // Every step uses up some of the user's plan, so a task that goes in circles must not run on unseen.
            steps += 1;
            let limit = step_limit().max(5);
            if steps > 1 && steps % limit == 1 && !run.ask(epoch, Phase::Asking, &format!("That was {limit} steps. Keep going?"))? {
                return Ok(Some(format!("Stopped after {limit} steps")));
            }
            run.say(epoch, "Thinking")?;
            let shot = Shot::take().map_err(Halt::Failed)?;
            let recent = log[log.len().saturating_sub(12)..].join("\n");
            let prompt = format!("{brief}\nRecent actions, oldest first:\n{recent}\nThe screenshot is {}x{} pixels.", shot.w, shot.h);
            if !run.guide {
                control::wake_browsers();
            }
            let reply = claude.next(&prompt, &shot);
            run.check(epoch)?; // if the user stepped in meanwhile, this reply is about an old screen or an old plan
            let action = reply?;
            doing = serde_json::to_string(&action).expect("plain data");

            match &action {
                Action::Done { summary } => return Ok(Some(summary.clone())),
                Action::Confirm { message, .. } => {
                    let yes = run.ask(epoch, Phase::Asking, message)?;
                    if yes {
                        approved = Some(Yes::to_claude(epoch, steps, message)); // not `action`, which they were not shown
                    }
                    log.push(format!("{doing} -> the user said {}", if yes { "yes" } else { "no, so do not do it" }));
                }
                Action::Annotate { shape, x, y, w, h, label, reason } => {
                    let (a, b) = (shot.to_screen(*x, *y), shot.to_screen(x + w, y + h));
                    let pointing = run.guide && *shape != Shape::Text; // text is for saying that the screen is still loading
                    overlay::draw(app, *shape, [a.x, a.y, b.x - a.x, b.y - a.y], label, pointing);
                    if pointing {
                        run.ask(epoch, Phase::Waiting, &format!("Your turn: {}", if label.is_empty() { reason } else { label }))?;
                        overlay::clear(app);
                        log.push(format!("{doing} -> shown, and the user has acted since"));
                        run.rest(epoch, 900)?;
                    } else {
                        run.say(epoch, reason)?;
                        log.push(format!("{doing} -> shown to the user"));
                        run.rest(epoch, 1500)?;
                    }
                }
                _ if run.guide => log.push(format!("{doing} -> refused: in guide mode only annotate and done work")),
                input => {
                    // Where it acts. A drag does its work where it ends, so that point comes first.
                    let points = match *input {
                        Action::Click { x, y, .. } | Action::Scroll { x, y, .. } => vec![shot.to_screen(x, y)],
                        Action::Drag { x, y, to_x, to_y, .. } => vec![shot.to_screen(to_x, to_y), shot.to_screen(x, y)],
                        _ => vec![],
                    };
                    let target = || overlay::pill_aside(&points, || Target::find(points.first().copied()));
                    let on = target();
                    let risk = control::risk(input, &on, &typed);
                    if let Some(risk) = risk {
                        let question = control::question(input, &on, risk, &typed);
                        if !approved.take().is_some_and(|yes| yes.covers(epoch, steps, risk, &question)) {
                            if !run.ask(epoch, Phase::Asking, &question)? {
                                log.push(format!("{doing} -> not done: the user said no"));
                                return Ok(None);
                            }
                            run.rest(epoch, 200)?; // focus is on its way back from the pill
                            if target() != on {
                                approved = Some(Yes::to_us(epoch, steps, question));
                                log.push(format!("{doing} -> the user said yes, but the screen changed first, so look again"));
                                return Ok(None);
                            }
                        }
                    }
                    if points.is_empty() && control::focus_is_ours() {
                        log.push(format!("{doing} -> not done: no app has keyboard focus, so click one first"));
                        return Ok(None);
                    }
                    overlay::clear(app);
                    run.say(epoch, input.reason())?;
                    let unsure = risk.is_none() && on.runs_lines(); // the field may already have held something
                    let done = overlay::pill_aside(&points, || run.perform(epoch, input, |x, y| shot.to_screen(x, y), speed(), unsure));
                    typed = control::typed_since_enter(&typed, input, &on, done.is_ok());
                    done?;
                    log.push(format!("{doing} -> done"));
                    // shortcut: a fixed wait for the screen to react; raise it if slow apps get misread (comparing shots costs 150 ms each)
                    run.rest(epoch, 400)?;
                }
            }
            Ok(None)
        };
        match step() {
            Ok(None) => {}
            Ok(Some(summary)) => return Ok(Some(summary)),
            Err(Halt::Failed(why)) => return Err(why),
            Err(Halt::Enter) => log.push(format!("{doing} -> typed up to an Enter that needs the user's yes, so send that Enter by itself")),
            Err(Halt::Changed) => {
                overlay::clear(app); // a guide marker belongs to the plan the user just dropped
                log.push(format!("{doing} (cut short: the user stepped in, so the screen may have changed)"));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(screen: (i32, i32)) -> Shot {
        let (w, h) = fit(screen).unwrap();
        Shot { jpeg: vec![], w, h, screen }
    }

    #[test]
    fn screenshots_are_never_resized_by_claude() {
        assert_eq!(fit((2880, 1800)), Some((1389, 868)));
        assert_eq!(fit((1920, 1080)), Some((1456, 819)));
        assert_eq!(fit((1280, 720)), Some((1280, 720)), "small screens are not enlarged");
        assert_eq!(fit((0, 0)), None);
        for screen in [(3840, 2160), (3440, 1440), (5120, 1440), (1800, 2880), (2256, 1504)] {
            let (w, h) = fit(screen).unwrap();
            assert!(w.max(h) <= 1568 && ((w + 27) / 28) * ((h + 27) / 28) <= 1568, "{screen:?} -> {w}x{h}");
            assert!((w as f64 / h as f64 - screen.0 as f64 / screen.1 as f64).abs() < 0.01, "{screen:?} -> {w}x{h}");
        }
    }

    #[test]
    fn clicks_map_back_to_the_same_screenshot_pixel() {
        for screen in [(2880, 1800), (1920, 1080), (3840, 2160), (1280, 720)] {
            let shot = shot(screen);
            for (x, y) in [(0, 0), (shot.w / 2, shot.h / 2), (shot.w - 1, shot.h - 1)] {
                let at = shot.to_screen(x, y);
                assert!((0..screen.0).contains(&at.x) && (0..screen.1).contains(&at.y));
                let back = ((2 * at.x + 1) * shot.w / (2 * screen.0), (2 * at.y + 1) * shot.h / (2 * screen.1));
                assert_eq!(back, (x, y), "{screen:?}");
            }
        }
    }
}
