//! Two authored test discs, not in the repository (skipped without them): folders and ISO images
//! read alike, titles have the right lengths, and the menus navigate as authored. The lengths and
//! buttons checked are those of these two discs.
//!
//! `LANTERN_TEST_DVD` and `LANTERN_TEST_BD` name their folders, which hold `disc.iso` beside `dvd`
//! (with `VIDEO_TS`) or `bluray` (with `BDMV`).

use std::path::Path;

use lantern_disc::{Disc, DiscKind, Nav, Outcome};

/// The test disc's folder from the environment variable `var`, if it is set.
fn test_disc(var: &str) -> Option<String> {
    let dir = std::env::var(var).ok().filter(|d| !d.is_empty());
    if dir.is_none() {
        eprintln!("skipped: {var} is not set");
    }
    dir
}

/// Press button `b` in the menu and play on until the next menu still; returns the button
/// selected there.
fn press_and_return(nav: &mut Nav, b: u16) -> Option<u16> {
    nav.select_button(b).unwrap();
    let mut o = nav.activate().unwrap();
    let mut saw_title = false;
    for _ in 0..20 {
        saw_title |= nav.playing().is_some_and(|p| !p.menu);
        o = match o {
            Outcome::Play { .. } => nav.reached().unwrap(),
            Outcome::Still(Some(_)) => nav.still_over().unwrap(),
            _ => break,
        };
    }
    assert!(saw_title && o == Outcome::Still(None), "{o:?}");
    nav.selected_button()
}

#[test]
fn dvd_folder_and_iso() {
    let Some(dvd) = test_disc("LANTERN_TEST_DVD") else { return };
    for root in [format!("{dvd}/dvd"), format!("{dvd}/disc.iso"), format!("{dvd}/dvd/VIDEO_TS")] {
        let disc = Disc::open(Path::new(&root)).unwrap();
        assert_eq!(disc.kind, DiscKind::Dvd);
        let frames: Vec<usize> = disc.titles().iter().map(|t| t.frames()).collect();
        assert_eq!(frames, [41765, 31243, 29840], "{root}");
        let mut nav = Nav::new(&disc).unwrap();
        assert_eq!(nav.start().unwrap(), Outcome::Play { from: 0, until: 24 });
        assert_eq!(nav.reached().unwrap(), Outcome::Still(None));
        assert_eq!(nav.buttons().len(), 4);
        // Title 3, then back in the menu on its button (dvdauthor: g3 = 3072; button = g3).
        assert_eq!(press_and_return(&mut nav, 3), Some(3));
    }
}

#[test]
fn bluray_folder_and_iso() {
    let Some(bd) = test_disc("LANTERN_TEST_BD") else { return };
    for root in [format!("{bd}/bluray"), format!("{bd}/disc.iso")] {
        let disc = Disc::open(Path::new(&root)).unwrap();
        assert_eq!(disc.kind, DiscKind::Bluray);
        let titles = disc.titles();
        let frames: Vec<usize> = titles.iter().map(|t| t.frames()).collect();
        assert_eq!(frames, [83531, 41528, 125059], "{root}");
        assert_eq!(titles[2].chapters, [0, 83531]);
        let mut nav = Nav::new(&disc).unwrap();
        assert!(matches!(nav.start().unwrap(), Outcome::Play { .. }));
        assert_eq!(nav.reached().unwrap(), Outcome::Still(None));
        let ids: Vec<u16> = nav.buttons().iter().map(|b| b.0).collect();
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert!(nav.overlay().is_some());
        // The second title, then back on its button.
        assert_eq!(press_and_return(&mut nav, ids[1]), Some(ids[1]));
    }
}
