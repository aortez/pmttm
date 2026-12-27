//! Independent, named contributions to a run. No browser code or HTML in the input.
use std::fs;
use std::io::{self, Error, ErrorKind, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use url::Url;

use super::{asset, invalid};

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Content {
    project: Option<String>,
    title: Option<String>,
    subtitle: Option<String>,
    markers: Vec<Marker>,
    sections: Vec<Section>,
    clips: Vec<Clip>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    at_s: f64,
    label: String,
    text: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Section {
    heading: String,
    text: Option<String>,
    at_s: Option<f64>,
    image: Option<Image>,
    table: Option<Table>,
    #[serde(default)]
    links: Vec<Link>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Image {
    path: String,
    alt: String,
    caption: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Link {
    label: String,
    url: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Clip {
    label: String,
    path: String,
    caption: Option<String>,
    start_s: f64,
    duration_s: f64,
}

impl Content {
    fn parse(dir: &Path, bytes: &[u8]) -> io::Result<Self> {
        let content: Self = serde_json::from_slice(bytes).map_err(invalid)?;
        for marker in &content.markers {
            check_time(marker.at_s)?;
        }
        for clip in &content.clips {
            check_time(clip.start_s)?;
            if clip.duration_s <= 0.0 {
                return Err(invalid("duration_s must be positive"));
            }
            asset(dir, &clip.path, "video/")?;
        }
        for section in &content.sections {
            if let Some(t) = section.at_s {
                check_time(t)?;
            }
            if let Some(image) = &section.image {
                asset(dir, &image.path, "image/")?;
            }
            if let Some(t) = &section.table
                && (t.columns.is_empty() || t.rows.iter().any(|r| r.len() != t.columns.len()))
            {
                return Err(invalid("table rows must match the column headings"));
            }
            for link in &section.links {
                if !Url::parse(&link.url).is_ok_and(|u| {
                    matches!(u.scheme(), "https" | "http")
                        && u.username().is_empty()
                        && u.password().is_none()
                }) {
                    return Err(invalid("links require an HTTP(S) URL without credentials"));
                }
            }
        }
        Ok(content)
    }

    fn merge(&mut self, other: Self) {
        if other.project.is_some() {
            self.project = other.project;
        }
        if other.title.is_some() {
            self.title = other.title;
        }
        if other.subtitle.is_some() {
            self.subtitle = other.subtitle;
        }
        self.markers.extend(other.markers);
        self.sections.extend(other.sections);
        self.clips.extend(other.clips);
    }

    pub(crate) fn media(&self) -> impl Iterator<Item = &str> {
        self.clips.iter().map(|c| c.path.as_str()).chain(
            self.sections
                .iter()
                .filter_map(|s| s.image.as_ref().map(|i| i.path.as_str())),
        )
    }

    pub(crate) fn load(dir: &Path, warnings: &mut Vec<String>) -> io::Result<Self> {
        let mut merged = Self::default();
        let mut paths = Vec::new();
        let main = dir.join("review.json");
        if main.try_exists()? {
            paths.push(main);
        }
        let fragments = dir.join("review.d");
        if fragments.try_exists()? {
            if fragments.is_symlink() {
                return Err(invalid("review.d cannot be a symlink"));
            }
            let mut files = Vec::new();
            for entry in fs::read_dir(fragments)? {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    files.push(path);
                }
            }
            files.sort();
            paths.extend(files);
        }
        for path in paths {
            let load = || {
                if path.is_symlink() || !path.is_file() {
                    return Err(invalid("expected a regular file"));
                }
                Self::parse(dir, &fs::read(&path)?)
            };
            match load() {
                Ok(part) => merged.merge(part),
                Err(e) => warnings.push(format!(
                    "Skipped {}. {e}",
                    path.strip_prefix(dir).unwrap().display()
                )),
            }
        }
        Ok(merged)
    }
}

fn check_time(seconds: f64) -> io::Result<()> {
    if seconds < 0.0 {
        return Err(invalid("elapsed time must be nonnegative"));
    }
    Ok(())
}

/// Validate before replacing the named fragment. Other contributors' files are untouched.
pub fn set_content(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(invalid(
            "use letters, digits, hyphens or underscores in a contribution name",
        ));
    }
    Content::parse(dir, bytes)?;
    let folder = dir.join("review.d");
    match fs::create_dir(&folder) {
        Err(e)
            if e.kind() == ErrorKind::AlreadyExists && !folder.is_symlink() && folder.is_dir() => {}
        Err(e) => return Err(Error::new(e.kind(), format!("cannot create review.d: {e}"))),
        Ok(()) => {}
    }
    let mut file = NamedTempFile::new_in(&folder)?;
    file.write_all(bytes)?;
    file.persist(folder.join(format!("{name}.json")))?;
    Ok(())
}
