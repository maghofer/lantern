//! What a disc holds and what its menus do: `disc_info <folder or .iso> [--nav] [--press N...]`.
//!
//! Lists the titles (segments, frames, chapters, audio); with `--nav`, starts the navigation as a
//! player would and prints each step (outcomes, buttons); `--press` activates buttons in turn.

use std::path::Path;

use lantern_disc::{Disc, Nav, Outcome};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let t = std::time::Instant::now();
    let disc = match Disc::open(Path::new(&args[0])) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    println!("{:?} {:?}, opened in {:.0?}", disc.kind, disc.name(), t.elapsed());
    for title in disc.titles() {
        println!("{} — {} frames at {:.3} fps ({}), chapters {:?}, audio {:?}", title.name, title.frames(), title.fps, title.duration_text(), title.chapters, title.audio);
        for s in &title.segments {
            println!("    {s:?}");
        }
    }
    if !args.iter().any(|a| a == "--nav") {
        return;
    }
    let presses: Vec<u16> = args.iter().skip_while(|a| *a != "--press").skip(1).filter_map(|a| a.parse().ok()).collect();
    let mut nav = Nav::new(&disc).expect("menus");
    let mut o = nav.start().expect("start");
    let mut presses = presses.into_iter();
    for _ in 0..40 {
        let p = nav.playing();
        println!("{o:?} at {} — {}", nav.location(), p.as_ref().map_or(String::new(), |p| format!("{} ({} frames)", p.key, p.title.frames())));
        if nav.has_buttons() {
            let ov = nav.overlay();
            println!("    buttons; selected {:?}; overlay {:?}", nav.selected_button(), ov.map(|o| (o.x, o.y, o.width, o.height)));
        }
        o = match o {
            Outcome::Play { .. } => nav.reached().expect("reached"),
            Outcome::Still(Some(_)) => nav.still_over().expect("still"),
            Outcome::Still(None) | Outcome::Highlight => match presses.next() {
                Some(b) => {
                    println!("    press {b}");
                    nav.select_button(b).expect("select");
                    nav.activate().expect("activate")
                }
                None => break,
            },
            Outcome::Stopped | Outcome::Nothing => break,
        };
    }
}
