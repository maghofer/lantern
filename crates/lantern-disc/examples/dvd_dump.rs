//! Dump a DVD's program chains (commands, cells) and menu buttons: `dvd_dump <disc>`.

use std::path::Path;

use lantern_disc::dvd::{Domain, nav};

fn hex(c: &[u8; 8]) -> String {
    c.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")
}

fn main() {
    let path = std::env::args().nth(1).expect("disc");
    let disc = lantern_disc::Disc::open(Path::new(&path)).expect("disc");
    let dvd = disc.dvd.expect("a DVD");
    if let Some(fp) = &dvd.vmg.first_play {
        println!("first play: pre {:?}", fp.pre.iter().map(hex).collect::<Vec<_>>());
    }
    let mut domains = vec![Domain::Vmgm];
    for n in 1..=dvd.vts.len() as u8 {
        domains.extend([Domain::Vtsm(n), Domain::Title(n)]);
    }
    for d in domains {
        let n = match d {
            Domain::Title(_) => dvd.ifo(d).map_or(0, |i| i.pgcs.len()),
            _ => dvd.ifo(d).map_or(0, |i| i.menu_pgcs().len()),
        };
        for p in 1..=n {
            let pgc = dvd.pgc(d, p).expect("pgc");
            println!("{d:?} PGC {p}: {} cells, still {}, next {}", pgc.cells.len(), pgc.still, pgc.next);
            for (name, cmds) in [("pre", &pgc.pre), ("post", &pgc.post), ("cell", &pgc.cell_commands)] {
                for c in cmds.iter() {
                    println!("    {name}: {}", hex(c));
                }
            }
            for c in &pgc.cells {
                println!("    cell {:?}", c);
            }
            if !matches!(d, Domain::Title(_))
                && let (Ok(v), Some(c)) = (dvd.vobs(d), pgc.cells.first())
            {
                let src = lantern_disc::Concat::new(vec![lantern_disc::Part { source: v, start: c.first_sector as u64 * 2048, len: (c.last_sector - c.first_sector + 1) as u64 * 2048 }], String::new());
                let m = nav::menu_data(&src, 4 << 20);
                if let Some(h) = m.highlight {
                    println!("    force select {} action {}", h.force_select, h.force_action);
                    for b in &h.buttons {
                        println!("    button {:?} cmd {}", (b.x0, b.y0, b.x1, b.y1, b.up, b.down), hex(&b.command));
                    }
                }
            }
        }
    }
}
