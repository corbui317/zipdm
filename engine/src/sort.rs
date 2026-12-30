//! Which folder a file goes to, by its type.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Serialize, Deserialize)]
pub struct Category {
    /// A name inside the Downloads folder, or a full path.
    pub folder: String,
    /// Separated by spaces.
    pub extensions: String,
}

/// Music, video, program, document, compressed and other, in that order. The last takes whatever the
/// rest don't, so its extensions are not used.
pub type Rules = [Category; 6];

fn defaults() -> Rules {
    [
        ("Music", "mp3 m4a aac flac wav ogg oga opus wma aif aiff"),
        ("Videos", "mp4 m4v mkv webm mov avi wmv flv mpg mpeg ts"),
        (
            "Programs",
            "exe msi msix appx appimage dmg pkg app apk deb rpm bat cmd sh jar",
        ),
        (
            "Documents",
            "pdf doc docx xls xlsx ppt pptx odt ods odp rtf txt md csv epub pages numbers key",
        ),
        ("Compressed", "zip rar 7z tar gz tgz bz2 xz zst cab iso"),
        ("Other", ""),
    ]
    .map(|(folder, extensions)| Category {
        folder: folder.to_string(),
        extensions: extensions.to_string(),
    })
}

pub struct Sorting {
    path: PathBuf,
    rules: Mutex<Rules>,
}

impl Sorting {
    pub fn load(path: PathBuf) -> Sorting {
        let rules = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_else(defaults);
        Sorting {
            path,
            rules: Mutex::new(rules),
        }
    }

    pub fn get(&self) -> Rules {
        self.rules.lock().unwrap().clone()
    }

    /// Applies the rules even if saving them fails. A category with no folder is refused.
    pub fn set(&self, mut rules: Rules) -> Result<(), String> {
        for category in &mut rules {
            category.folder = category.folder.trim().to_string();
            if category.folder.is_empty() {
                return Err("Every type needs a folder.".to_string());
            }
            category.extensions = category
                .extensions
                .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                .map(|e| e.trim_start_matches(['*', '.']).to_lowercase())
                .filter(|e| !e.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
        }
        // Written under the lock, so two changes can't be saved in the wrong order.
        let mut current = self.rules.lock().unwrap();
        *current = rules;
        serde_json::to_vec(&*current)
            .map_err(std::io::Error::from)
            .and_then(|bytes| crate::record::replace(&self.path, &bytes))
            .map_err(crate::save_error)
    }

    /// The folder for a file called `name`, inside `downloads` unless its category has a full path.
    pub fn folder(&self, downloads: &Path, name: &str) -> PathBuf {
        let rules = self.rules.lock().unwrap();
        let extension = name
            .rsplit_once('.')
            .map_or(String::new(), |(_, e)| e.to_lowercase());
        let category = rules[..5]
            .iter()
            .find(|c| c.extensions.split(' ').any(|e| !e.is_empty() && e == extension))
            .unwrap_or(&rules[5]);
        downloads.join(&category.folder)
    }
}
