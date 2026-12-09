use std::sync::Mutex;

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn push(line: String) {
    if let Ok(mut l) = LINES.lock() {
        l.push(line);
    }
}

pub fn take() -> Vec<String> {
    LINES.lock().map(|mut l| std::mem::take(&mut *l)).unwrap_or_default()
}
