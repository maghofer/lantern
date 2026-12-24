//! Digital Cinema Packages (SMPTE and Interop): the asset map, the composition playlists (CPLs)
//! and their reels. A CPL is a title: its reels are segments, each a picture track file (JPEG 2000
//! MXF) with its sound track file (PCM MXF) beside it.
//!
//! A version file (VF) package names assets of its original version (OV) without carrying them;
//! those are looked up in the asset maps of the folders next to it. Encrypted track files (a
//! `KeyId` in the CPL) need a KDM and are refused: Lantern does not decrypt.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lantern_core::FileBytes;

use crate::{DiscError, Segment, SegmentSound, Title};

/// Does `dir` hold a DCP (an asset map)? Two existence checks.
pub fn is_dcp_dir(dir: &Path) -> bool {
    dir.join("ASSETMAP.xml").is_file() || dir.join("ASSETMAP").is_file()
}

/// Is `name` a file that names a DCP (its asset map or volume index)? No I/O.
pub fn is_dcp_file_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == "assetmap" || n == "assetmap.xml" || n == "volindex" || n == "volindex.xml"
}

/// One track file of a reel, as the CPL describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub id: String,
    /// The file, if the asset map (or one next to it) has it.
    pub file: Option<PathBuf>,
    /// Frames per second (numerator, denominator).
    pub edit_rate: (u32, u32),
    /// First frame used, in the file's edit units.
    pub entry_point: u64,
    /// Frames used.
    pub duration: u64,
    pub encrypted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reel {
    pub picture: Option<Track>,
    pub sound: Option<Track>,
    /// Has subtitles (not shown yet).
    pub subtitles: bool,
}

/// A composition playlist.
#[derive(Clone, Debug, PartialEq)]
pub struct Cpl {
    pub id: String,
    pub title: String,
    /// "feature", "trailer", ...
    pub kind: String,
    pub file: PathBuf,
    pub reels: Vec<Reel>,
    /// SMPTE (else Interop).
    pub smpte: bool,
}

impl Cpl {
    pub fn encrypted(&self) -> bool {
        self.reels.iter().flat_map(|r| [&r.picture, &r.sound]).flatten().any(|t| t.encrypted)
    }

    pub fn fps(&self) -> f64 {
        self.reels.iter().find_map(|r| r.picture.as_ref()).map_or(24.0, |t| t.edit_rate.0 as f64 / t.edit_rate.1.max(1) as f64)
    }
}

/// An opened DCP folder.
pub struct Dcp {
    pub root: PathBuf,
    pub cpls: Vec<Cpl>,
    /// Asset files that were not found (VF without its OV, missing files).
    pub missing: usize,
}

impl Dcp {
    /// Read the asset map and every CPL in it.
    pub fn open(root: &Path) -> Result<Dcp, DiscError> {
        let name = root.display().to_string();
        let mut assets = read_assetmap(root).map_err(|e| DiscError::Io(format!("{name}: {e}")))?;
        let mut cpls = Vec::new();
        for file in assets.values() {
            if !file.extension().is_some_and(|e| e.eq_ignore_ascii_case("xml")) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(file) else { continue };
            if element(&text, "CompositionPlaylist").is_none() {
                continue;
            }
            cpls.push(parse_cpl(&text, file));
        }
        if cpls.is_empty() {
            return Err(DiscError::Format(format!("{name}: no composition playlist (CPL) in the DCP")));
        }
        // A VF names assets of its OV: look in the asset maps of the folders next to this one.
        let unresolved = |a: &HashMap<String, PathBuf>| cpls.iter().flat_map(|c| &c.reels).flat_map(|r| [&r.picture, &r.sound]).flatten().any(|t| !a.contains_key(&t.id));
        if unresolved(&assets)
            && let Some(parent) = root.parent()
            && let Ok(dir) = std::fs::read_dir(parent)
        {
            for e in dir.flatten() {
                let p = e.path();
                if p != root && p.is_dir() && is_dcp_dir(&p) {
                    for (id, f) in read_assetmap(&p).unwrap_or_default() {
                        assets.entry(id).or_insert(f);
                    }
                }
            }
        }
        let mut missing = 0;
        for t in cpls.iter_mut().flat_map(|c| &mut c.reels).flat_map(|r| [&mut r.picture, &mut r.sound]).flatten() {
            t.file = assets.get(&t.id).filter(|f| f.is_file()).cloned();
            missing += t.file.is_none() as usize;
        }
        // Features first, then by title.
        cpls.sort_by(|a, b| (a.kind != "feature", &a.title).cmp(&(b.kind != "feature", &b.title)));
        Ok(Dcp { root: root.to_path_buf(), cpls, missing })
    }

    /// The CPLs as titles (encrypted ones and ones without pictures left out).
    pub fn titles(&self) -> Vec<Title> {
        let mut out = Vec::new();
        for (i, c) in self.cpls.iter().enumerate() {
            if c.encrypted() {
                continue;
            }
            let mut segments = Vec::new();
            let mut chapters = Vec::new();
            let mut at = 0;
            for (n, r) in c.reels.iter().enumerate() {
                let Some(p) = &r.picture else { continue };
                let Some(file) = &p.file else { continue };
                let Ok(source) = FileBytes::open(file) else { continue };
                let rate = |t: &Track| t.edit_rate.0 as f64 / t.edit_rate.1.max(1) as f64;
                let sound = r.sound.as_ref().and_then(|s| Some(SegmentSound { file: s.file.clone()?, t0: s.entry_point as f64 / rate(s).max(1.0) }));
                chapters.push(at);
                at += p.duration as usize;
                segments.push(Segment {
                    source: Arc::new(source),
                    frames: p.duration as usize,
                    // MXF picture tracks count in edit units (time base 1 / edit rate).
                    start_pts: (p.entry_point > 0).then_some(p.entry_point as i64),
                    cells: vec![n],
                    file: Some(file.clone()),
                    sound,
                });
            }
            if segments.is_empty() {
                continue;
            }
            let audio = if segments.iter().any(|s| s.sound.is_some()) { vec!["DCP sound".to_string()] } else { Vec::new() };
            out.push(Title { number: i + 1, name: c.title.clone(), segments, fps: c.fps(), chapters, audio, angles: 1 });
        }
        out
    }

    /// Are all its CPLs encrypted?
    pub fn encrypted(&self) -> bool {
        self.cpls.iter().all(Cpl::encrypted)
    }
}

/// Asset id (lowercase, without `urn:uuid:`) to file, from the folder's asset map.
fn read_assetmap(root: &Path) -> std::io::Result<HashMap<String, PathBuf>> {
    let file = [root.join("ASSETMAP.xml"), root.join("ASSETMAP")].into_iter().find(|p| p.is_file());
    let Some(file) = file else { return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no ASSETMAP")) };
    let text = std::fs::read_to_string(file)?;
    let mut out = HashMap::new();
    for asset in elements(&text, "Asset") {
        let (Some(id), Some(path)) = (text_of(asset, "Id"), elements(asset, "Chunk").first().and_then(|c| text_of(c, "Path"))) else { continue };
        let path = path.strip_prefix("file:///").or_else(|| path.strip_prefix("file://")).unwrap_or(&path).replace('\\', "/");
        out.insert(uuid(&id), root.join(path.trim_start_matches('/')));
    }
    Ok(out)
}

fn parse_cpl(text: &str, file: &Path) -> Cpl {
    let head = element(text, "CompositionPlaylist").unwrap_or(text);
    let smpte = text.contains("smpte-ra.org/schemas/429-7");
    let title = text_of(head, "ContentTitleText").or_else(|| text_of(head, "AnnotationText")).unwrap_or_else(|| file.file_stem().map_or(String::new(), |s| s.to_string_lossy().into_owned()));
    let kind = text_of(head, "ContentKind").unwrap_or_default().to_ascii_lowercase();
    let reels = elements(text, "Reel")
        .into_iter()
        .map(|r| {
            let track = |name: &str| element(r, name).map(parse_track);
            Reel {
                picture: track("MainPicture").or_else(|| track("MainStereoscopicPicture")),
                sound: track("MainSound"),
                subtitles: element(r, "MainSubtitle").is_some() || element(r, "ClosedCaption").is_some(),
            }
        })
        .collect();
    Cpl { id: text_of(head, "Id").map(|i| uuid(&i)).unwrap_or_default(), title, kind, file: file.to_path_buf(), reels, smpte }
}

fn parse_track(x: &str) -> Track {
    let num = |name: &str| text_of(x, name).and_then(|v| v.trim().parse::<u64>().ok());
    let edit_rate = text_of(x, "EditRate")
        .and_then(|v| {
            let mut it = v.split_whitespace().map(|n| n.parse::<u32>().ok());
            Some((it.next()??, it.next().flatten().unwrap_or(1)))
        })
        .unwrap_or((24, 1));
    let entry_point = num("EntryPoint").unwrap_or(0);
    let duration = num("Duration").or_else(|| num("IntrinsicDuration").map(|d| d.saturating_sub(entry_point))).unwrap_or(0);
    Track { id: text_of(x, "Id").map(|i| uuid(&i)).unwrap_or_default(), file: None, edit_rate, entry_point, duration, encrypted: text_of(x, "KeyId").is_some_and(|k| !k.is_empty()) }
}

fn uuid(id: &str) -> String {
    id.trim().trim_start_matches("urn:uuid:").to_ascii_lowercase()
}

// A minimal XML reader for the regular, machine-written DCP files: elements by local name
// (any namespace prefix), not nested in themselves, text with the five standard entities.

/// The start tag of element `name` at or after `from`: (tag start, content start, empty `<name/>`).
fn find_start(x: &str, name: &str, mut from: usize) -> Option<(usize, usize, bool)> {
    while let Some(i) = x[from..].find('<').map(|i| i + from) {
        from = i + 1;
        let rest = &x[i + 1..];
        let end = rest.find(|c: char| c.is_whitespace() || c == '>' || c == '/')?;
        let tag = &rest[..end];
        let local = tag.rsplit(':').next().unwrap_or(tag);
        if local == name && !tag.starts_with(['/', '?', '!']) {
            let close = rest.find('>')?;
            let empty = rest[..close].ends_with('/');
            return Some((i, i + 1 + close + 1, empty));
        }
    }
    None
}

/// Content of every element `name` in `x`.
fn elements<'a>(x: &'a str, name: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some((_, start, empty)) = find_start(x, name, from) {
        if empty {
            out.push("");
            from = start;
            continue;
        }
        let Some(end) = find_end(x, name, start) else { break };
        out.push(&x[start..end]);
        from = end;
    }
    out
}

/// Where the end tag of `name` begins, after `from`.
fn find_end(x: &str, name: &str, mut from: usize) -> Option<usize> {
    while let Some(i) = x[from..].find("</").map(|i| i + from) {
        let rest = &x[i + 2..];
        let end = rest.find('>')?;
        let tag = rest[..end].trim();
        if tag.rsplit(':').next() == Some(name) {
            return Some(i);
        }
        from = i + 2;
    }
    None
}

fn element<'a>(x: &'a str, name: &str) -> Option<&'a str> {
    let (_, start, empty) = find_start(x, name, 0)?;
    if empty {
        return Some("");
    }
    Some(&x[start..find_end(x, name, start)?])
}

/// The text of the first element `name` (trimmed, entities decoded).
fn text_of(x: &str, name: &str) -> Option<String> {
    let t = element(x, name)?.trim();
    Some(t.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CPL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<CompositionPlaylist xmlns="http://www.smpte-ra.org/schemas/429-7/2006/CPL">
  <Id>urn:uuid:6cacbd4b-d3a4-43c9-a5d8-f8fb222763ab</Id>
  <AnnotationText>Annotation</AnnotationText>
  <ContentTitleText>Film &amp; Ton</ContentTitleText>
  <ContentKind>feature</ContentKind>
  <RatingList/>
  <ReelList>
    <Reel>
      <Id>urn:uuid:417e30cf-0000-0000-0000-000000000001</Id>
      <AssetList>
        <MainPicture>
          <Id>urn:uuid:AAAA0000-0000-0000-0000-000000000001</Id>
          <EditRate>25 1</EditRate>
          <IntrinsicDuration>1000</IntrinsicDuration>
          <EntryPoint>0</EntryPoint>
          <Duration>900</Duration>
          <FrameRate>25 1</FrameRate>
        </MainPicture>
        <MainSound>
          <Id>urn:uuid:bbbb0000-0000-0000-0000-000000000001</Id>
          <EditRate>25 1</EditRate>
          <IntrinsicDuration>1000</IntrinsicDuration>
          <EntryPoint>0</EntryPoint>
          <Duration>900</Duration>
        </MainSound>
      </AssetList>
    </Reel>
    <Reel>
      <AssetList>
        <cpl:MainPicture xmlns:cpl="x">
          <cpl:Id>urn:uuid:aaaa0000-0000-0000-0000-000000000002</cpl:Id>
          <cpl:EditRate>25 1</cpl:EditRate>
          <cpl:IntrinsicDuration>500</cpl:IntrinsicDuration>
          <cpl:EntryPoint>250</cpl:EntryPoint>
          <cpl:KeyId>urn:uuid:cccc</cpl:KeyId>
        </cpl:MainPicture>
        <MainSubtitle><Id>x</Id></MainSubtitle>
      </AssetList>
    </Reel>
  </ReelList>
</CompositionPlaylist>"#;

    #[test]
    fn reads_a_cpl() {
        let c = parse_cpl(CPL, Path::new("cpl.xml"));
        assert_eq!(c.title, "Film & Ton");
        assert_eq!(c.kind, "feature");
        assert!(c.smpte);
        assert_eq!(c.id, "6cacbd4b-d3a4-43c9-a5d8-f8fb222763ab");
        assert_eq!(c.reels.len(), 2);
        let p = c.reels[0].picture.as_ref().unwrap();
        assert_eq!((p.id.as_str(), p.edit_rate, p.entry_point, p.duration, p.encrypted), ("aaaa0000-0000-0000-0000-000000000001", (25, 1), 0, 900, false));
        assert_eq!(c.reels[0].sound.as_ref().unwrap().duration, 900);
        // Prefixed elements, a missing Duration (intrinsic minus entry point), a key.
        let p2 = c.reels[1].picture.as_ref().unwrap();
        assert_eq!((p2.entry_point, p2.duration, p2.encrypted), (250, 250, true));
        assert!(c.reels[1].subtitles && c.reels[1].sound.is_none());
        assert!(c.encrypted());
        assert_eq!(c.fps(), 25.0);
    }

    #[test]
    fn opens_a_dcp_folder_and_finds_ov_assets_next_to_it() {
        let base = std::env::temp_dir().join(format!("lantern-dcp-test-{}", std::process::id()));
        let (ov, vf) = (base.join("Film_OV"), base.join("Film_VF"));
        std::fs::create_dir_all(&ov).unwrap();
        std::fs::create_dir_all(&vf).unwrap();
        let map = |entries: &[(&str, &str)]| {
            let assets: String = entries.iter().map(|(id, p)| format!("<Asset><Id>urn:uuid:{id}</Id><ChunkList><Chunk><Path>{p}</Path></Chunk></ChunkList></Asset>")).collect();
            format!(r#"<?xml version="1.0"?><AssetMap xmlns="http://www.digicine.com/PROTO-ASDCP-AM-20040311#"><AssetList>{assets}</AssetList></AssetMap>"#)
        };
        // OV: the picture and sound; VF: only a CPL using the OV's picture and sound.
        std::fs::write(ov.join("ASSETMAP"), map(&[("aaaa0000-0000-0000-0000-000000000001", "pic.mxf"), ("bbbb0000-0000-0000-0000-000000000001", "snd.mxf")])).unwrap();
        std::fs::write(ov.join("pic.mxf"), b"x").unwrap();
        std::fs::write(ov.join("snd.mxf"), b"x").unwrap();
        // The CPL with its first reel only.
        let cpl = CPL.split("<Reel>").take(2).collect::<Vec<_>>().join("<Reel>") + "</ReelList></CompositionPlaylist>";
        std::fs::write(vf.join("ASSETMAP.xml"), map(&[("6cacbd4b-d3a4-43c9-a5d8-f8fb222763ab", "cpl.xml")])).unwrap();
        std::fs::write(vf.join("cpl.xml"), cpl).unwrap();
        assert!(is_dcp_dir(&vf) && !is_dcp_dir(&base));
        let d = Dcp::open(&vf).unwrap();
        assert_eq!((d.cpls.len(), d.missing), (1, 0));
        let t = d.titles();
        assert_eq!(t.len(), 1);
        assert_eq!((t[0].frames(), t[0].fps, t[0].name.as_str()), (900, 25.0, "Film & Ton"));
        let s = &t[0].segments[0];
        assert_eq!(s.file.as_deref(), Some(ov.join("pic.mxf").as_path()));
        assert_eq!(s.sound.as_ref().map(|s| (s.file.clone(), s.t0)), Some((ov.join("snd.mxf"), 0.0)));
        std::fs::remove_dir_all(&base).ok();
    }
}
