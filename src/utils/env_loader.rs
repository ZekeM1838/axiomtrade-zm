use std::collections::HashMap;
use std::fs;
use std::path::Path;

/// Custom environment loader that properly handles special characters
pub struct EnvLoader {
    vars: HashMap<String, String>,
}

impl EnvLoader {
    /// Load environment variables from .env file
    /// 
    /// # Arguments
    /// 
    /// * `path` - &Path - Path to the .env file
    /// 
    /// # Returns
    /// 
    /// Result<Self, std::io::Error> - The loaded environment variables
    pub fn from_file(path: &Path) -> Result<Self, std::io::Error> {
        let contents = fs::read_to_string(path)?;
        Ok(Self::from_string(&contents))
    }
    
    /// Load environment variables from a string
    /// 
    /// # Arguments
    /// 
    /// * `contents` - &str - The .env file contents
    /// 
    /// # Returns
    /// 
    /// EnvLoader - The loaded environment variables
    pub fn from_string(contents: &str) -> Self {
        let mut vars = HashMap::new();
        
        for line in contents.lines() {
            let line = line.trim();
            
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            
            if let Some(eq_pos) = line.find('=') {
                let key = line[..eq_pos].trim().to_string();
                let value = line[eq_pos + 1..].trim();
                
                let parsed_value = if (value.starts_with('"') && value.ends_with('"')) 
                    || (value.starts_with('\'') && value.ends_with('\'')) {
                    value[1..value.len() - 1].to_string()
                } else if value.starts_with('"') || value.starts_with('\'') {
                    value.to_string()
                } else {
                    value.to_string()
                };
                
                vars.insert(key, parsed_value);
            }
        }
        
        Self { vars }
    }
    
    /// Get a variable value
    /// 
    /// # Arguments
    /// 
    /// * `key` - &str - The variable name
    /// 
    /// # Returns
    /// 
    /// Option<String> - The variable value if it exists
    pub fn get(&self, key: &str) -> Option<String> {
        self.vars.get(key).cloned()
    }
    
    /// Get a variable value or return an error
    /// 
    /// # Arguments
    /// 
    /// * `key` - &str - The variable name
    /// 
    /// # Returns
    /// 
    /// Result<String, String> - The variable value or error message
    pub fn get_required(&self, key: &str) -> Result<String, String> {
        self.get(key)
            .ok_or_else(|| format!("{} not found in environment", key))
    }
    
    /// Apply loaded variables to the process environment
    pub fn apply_to_env(&self) {
        for (key, value) in &self.vars {
            unsafe {
                std::env::set_var(key, value);
            }
        }
    }
    
    /// Load .env file and apply to environment (convenience method)
    /// 
    /// # Returns
    /// 
    /// Result<(), std::io::Error> - Success or error
    pub fn load() -> Result<(), std::io::Error> {
        let loader = Self::from_file(Path::new(".env"))?;
        loader.apply_to_env();
        Ok(())
    }
}

/// Load `.env` into the process environment and say exactly which line broke
/// if it cannot be parsed.
///
/// dotenvy stops at the first line it cannot parse and loads nothing after
/// it. `dotenv().ok()` swallows that, so every later key silently falls back
/// to its default — which is how session tokens at the bottom of the file
/// went missing while everything above a bad line loaded fine.
///
/// The message names the line number and the key but never echoes the line:
/// the broken line could be a password or a token.
///
/// `Ok(false)` when there is no `.env` at all.
pub fn load_dotenv_strict() -> Result<bool, String> {
    load_dotenv_strict_from(Path::new(".env"))
}

pub fn load_dotenv_strict_from(path: &Path) -> Result<bool, String> {
    if !path.exists() {
        return Ok(false);
    }
    match dotenvy::from_path(path) {
        Ok(()) => Ok(true),
        Err(dotenvy::Error::LineParse(..)) => Err(describe_bad_line(path)),
        Err(dotenvy::Error::Io(e)) => Err(format!("{} could not be read: {e}", path.display())),
        Err(_) => Err(format!("{} could not be loaded", path.display())),
    }
}

/// Find the line dotenvy choked on. Its error carries only a fragment of the
/// value, so count the entries that DO parse; the next entry line is the
/// culprit. Assumes one entry per line, which holds for this project's file.
fn locate_bad_line(path: &Path) -> Option<(usize, String)> {
    let parsed = dotenvy::from_path_iter(path).ok()?.take_while(|r| r.is_ok()).count();
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .enumerate()
        .filter(|(_, l)| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .nth(parsed)
        .map(|(i, l)| (i + 1, l.trim().to_string()))
}

fn describe_bad_line(path: &Path) -> String {
    let (line_no, line) = match locate_bad_line(path) {
        Some((n, l)) => (format!("line {n}"), l),
        None => ("line ?".to_string(), String::new()),
    };
    let (key, value) = line.split_once('=').unwrap_or(("", ""));
    let key = key.trim().trim_start_matches("export ").trim();
    let key = if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        key
    } else {
        "unrecognised key"
    };
    let value = value.trim();
    let hint = if !value.starts_with(['"', '\'']) && value.contains(char::is_whitespace) {
        "its value contains a space, so wrap the value in double quotes"
    } else {
        "check its quoting"
    };
    format!(
        "{} {line_no} ({key}) could not be parsed: {hint}. Every key after that line was ignored.",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_env(contents: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("envtest-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".env");
        fs::write(&p, contents).unwrap();
        p
    }

    /// The failure that hid the session tokens: an unquoted path with a space
    /// stops dotenvy, and every key after it is never loaded.
    #[test]
    fn an_unquoted_space_stops_loading_and_the_error_names_the_line_not_the_value() {
        let p = temp_env("STRICT_BEFORE_7Q=1\nSTRICT_PATH_7Q=/Applications/Google Chrome.app/x\nSTRICT_AFTER_7Q=secret-token\n");
        let err = load_dotenv_strict_from(&p).unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("STRICT_PATH_7Q"), "{err}");
        assert!(err.contains("double quotes"), "{err}");
        assert!(!err.contains("Google Chrome"), "the line itself must never be echoed: {err}");

        assert_eq!(std::env::var("STRICT_BEFORE_7Q").as_deref(), Ok("1"));
        assert!(std::env::var("STRICT_AFTER_7Q").is_err(), "keys after the bad line are not loaded");
    }

    #[test]
    fn a_quoted_path_loads_everything() {
        let p = temp_env("STRICT_OK_PATH_7Q=\"/Applications/Google Chrome.app/x\"\nSTRICT_OK_AFTER_7Q=2\n");
        assert_eq!(load_dotenv_strict_from(&p), Ok(true));
        assert_eq!(std::env::var("STRICT_OK_PATH_7Q").as_deref(), Ok("/Applications/Google Chrome.app/x"));
        assert_eq!(std::env::var("STRICT_OK_AFTER_7Q").as_deref(), Ok("2"));
    }

    #[test]
    fn a_missing_env_file_is_not_an_error() {
        assert_eq!(load_dotenv_strict_from(Path::new("/nonexistent/.env")), Ok(false));
    }

    #[test]
    fn test_parse_simple() {
        let contents = "KEY=value\nKEY2=value2";
        let loader = EnvLoader::from_string(contents);
        assert_eq!(loader.get("KEY"), Some("value".to_string()));
        assert_eq!(loader.get("KEY2"), Some("value2".to_string()));
    }
    
    #[test]
    fn test_parse_with_quotes() {
        let contents = r#"
            KEY1="value with spaces"
            KEY2='value with $special'
            KEY3=no_quotes$
        "#;
        let loader = EnvLoader::from_string(contents);
        assert_eq!(loader.get("KEY1"), Some("value with spaces".to_string()));
        assert_eq!(loader.get("KEY2"), Some("value with $special".to_string()));
        assert_eq!(loader.get("KEY3"), Some("no_quotes$".to_string()));
    }
    
    #[test]
    fn test_special_characters() {
        let contents = r#"
            PASSWORD=Kulwinderkaur2024$
            EMAIL=test@example.com
            TOKEN=abc$def#ghi!
        "#;
        let loader = EnvLoader::from_string(contents);
        assert_eq!(loader.get("PASSWORD"), Some("Kulwinderkaur2024$".to_string()));
        assert_eq!(loader.get("EMAIL"), Some("test@example.com".to_string()));
        assert_eq!(loader.get("TOKEN"), Some("abc$def#ghi!".to_string()));
    }
    
    #[test]
    fn test_comments_and_empty_lines() {
        let contents = r#"
            # This is a comment
            KEY1=value1
            
            # Another comment
            KEY2=value2
        "#;
        let loader = EnvLoader::from_string(contents);
        assert_eq!(loader.get("KEY1"), Some("value1".to_string()));
        assert_eq!(loader.get("KEY2"), Some("value2".to_string()));
        assert_eq!(loader.get("#"), None);
    }
}