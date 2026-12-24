//! A plain marker list as CSV, for other tools (UTF-8 with a BOM so Excel opens it right).

use crate::model::Marker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CsvOptions {
    /// `;` (Excel in German-speaking countries) or `,`.
    pub separator: char,
    pub bom: bool,
}

impl Default for CsvOptions {
    fn default() -> Self {
        CsvOptions { separator: ';', bom: true }
    }
}

fn field(s: &str, sep: char) -> String {
    if s.contains([sep, '"', '\n', '\r']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

/// One row per marker, sorted by frame. `tc` gives the timecode text of a frame.
pub fn write(markers: &[Marker], tc: impl Fn(i64) -> String, o: &CsvOptions) -> String {
    let sep = o.separator;
    let mut sorted: Vec<&Marker> = markers.iter().collect();
    sorted.sort_by_key(|m| (m.frame, m.id));
    let mut out = String::new();
    if o.bom {
        out.push('\u{feff}');
    }
    let head = ["Frame", "End frame", "Timecode", "Duration", "Colour", "Name", "Comment"];
    out.push_str(&head.join(&sep.to_string()));
    out.push_str("\r\n");
    for m in sorted {
        let cols = [
            m.frame.to_string(),
            m.end_frame().to_string(),
            tc(m.frame),
            m.duration.max(1).to_string(),
            m.colour.name().to_string(),
            field(&m.name, sep),
            field(&m.comment, sep),
        ];
        out.push_str(&cols.join(&sep.to_string()));
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Colour;

    #[test]
    fn quotes_what_needs_it() {
        let mut m = Marker::new(5, Colour::Red);
        m.name = "a; b".into();
        m.comment = "say \"hi\"\nthen\u{e4}".into();
        let text = write(&[m], |f| format!("tc{f}"), &CsvOptions::default());
        let mut lines = text.split("\r\n");
        assert_eq!(lines.next().unwrap(), "\u{feff}Frame;End frame;Timecode;Duration;Colour;Name;Comment");
        assert_eq!(lines.next().unwrap(), "5;5;tc5;1;Red;\"a; b\";\"say \"\"hi\"\"\nthen\u{e4}\"");
        let comma = write(&[Marker::new(1, Colour::Blue)], |_| "x".into(), &CsvOptions { separator: ',', bom: false });
        assert_eq!(comma, "Frame,End frame,Timecode,Duration,Colour,Name,Comment\r\n1,1,x,1,Blue,,\r\n");
    }
}
