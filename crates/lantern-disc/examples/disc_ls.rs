//! List the files of a disc folder or ISO image: `disc_ls <folder or .iso> [dir]`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = std::path::Path::new(&args[0]);
    let fs = if path.is_dir() { lantern_disc::DiscFs::folder(path) } else { lantern_disc::DiscFs::image(path).expect("open image") };
    println!("label: {:?}", fs.label());
    let mut dirs = vec![args.get(1).cloned().unwrap_or_default()];
    while let Some(d) = dirs.pop() {
        for e in fs.list(&d).expect("list").iter() {
            let p = if d.is_empty() { e.name.clone() } else { format!("{d}/{}", e.name) };
            println!("{:>12} {}{}", e.size, p, if e.is_dir { "/" } else { "" });
            if e.is_dir {
                dirs.push(p);
            }
        }
    }
}
