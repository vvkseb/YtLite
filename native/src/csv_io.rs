//! Zero-dependency Google Takeout `subscriptions.csv` import/export and native file dialogs.

use crate::{store::Subscription, youtube};
use std::path::PathBuf;

/// Parse a single RFC-4180 CSV line (handles quoted fields and `""` escapes).
fn parse_csv_row(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(c);
            }
        } else {
            match c {
                ',' => {
                    fields.push(current.trim().to_string());
                    current.clear();
                }
                '"' if current.is_empty() => {
                    in_quotes = true;
                }
                _ => current.push(c),
            }
        }
    }
    fields.push(current.trim().to_string());
    fields
}

/// Escape a CSV field per RFC-4180.
fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Parse Google Takeout `subscriptions.csv` (or simple `UC...` / `UC...,Title` lines).
pub fn parse_subscriptions_csv(text: &str) -> Vec<Subscription> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut id_col: Option<usize> = None;
    let mut title_col: Option<usize> = None;
    let mut header_seen = false;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let cols = parse_csv_row(line);

        if !header_seen {
            header_seen = true;
            let lower: Vec<String> = cols.iter().map(|c| c.to_ascii_lowercase()).collect();
            if let Some(pos) = lower
                .iter()
                .position(|h| h == "channel id" || h == "channel_id" || h == "id")
            {
                id_col = Some(pos);
                title_col = lower
                    .iter()
                    .position(|h| h == "channel title" || h == "title" || h == "name");
                continue;
            }
        }

        let candidate_id = id_col
            .and_then(|i| cols.get(i))
            .map(String::as_str)
            .or_else(|| cols.iter().map(String::as_str).find(|c| youtube::is_channel_id(c)));

        let Some(id) = candidate_id.map(str::trim).filter(|c| youtube::is_channel_id(c)) else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }

        let title = title_col
            .and_then(|i| cols.get(i))
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .or_else(|| {
                if id_col.is_none() && cols.len() >= 2 && cols[0] == id {
                    let t = cols[1].trim();
                    if !t.is_empty() && !t.starts_with("http") {
                        return Some(t);
                    }
                }
                None
            })
            .unwrap_or(id);

        out.push(Subscription {
            channel_id: id.to_string(),
            title: title.to_string(),
        });
    }
    out
}

/// Export subscriptions in Google Takeout `subscriptions.csv` format.
pub fn export_subscriptions_csv(subs: &[Subscription]) -> String {
    let mut out = String::from("Channel Id,Channel Url,Channel Title\r\n");
    for sub in subs {
        let url = format!("http://www.youtube.com/channel/{}", sub.channel_id);
        out.push_str(&format!(
            "{},{},{}\r\n",
            csv_escape(&sub.channel_id),
            csv_escape(&url),
            csv_escape(&sub.title)
        ));
    }
    out
}

#[cfg(windows)]
mod win_dialog {
    use std::path::PathBuf;

    #[repr(C)]
    struct OpenFileNameW {
        l_struct_size: u32,
        hwnd_owner: *mut std::ffi::c_void,
        h_instance: *mut std::ffi::c_void,
        lpstr_filter: *const u16,
        lpstr_custom_filter: *mut u16,
        n_max_cust_filter: u32,
        n_filter_index: u32,
        lpstr_file: *mut u16,
        n_max_file: u32,
        lpstr_file_title: *mut u16,
        n_max_file_title: u32,
        lpstr_initial_dir: *const u16,
        lpstr_title: *const u16,
        flags: u32,
        n_file_offset: u16,
        n_file_extension: u16,
        lpstr_def_ext: *const u16,
        l_cust_data: isize,
        lpfn_hook: *const std::ffi::c_void,
        lp_template_name: *const u16,
        pv_reserved: *mut std::ffi::c_void,
        dw_reserved: u32,
        flags_ex: u32,
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn GetOpenFileNameW(ofn: *mut OpenFileNameW) -> i32;
        fn GetSaveFileNameW(ofn: *mut OpenFileNameW) -> i32;
    }

    const OFN_FILEMUSTEXIST: u32 = 0x0000_1000;
    const OFN_PATHMUSTEXIST: u32 = 0x0000_0800;
    const OFN_OVERWRITEPROMPT: u32 = 0x0000_0002;
    const OFN_NOCHANGEDIR: u32 = 0x0000_0008;

    fn wide_z(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn filter_csv() -> Vec<u16> {
        "CSV files (*.csv)\0*.csv\0All files (*.*)\0*.*\0\0"
            .encode_utf16()
            .collect()
    }

    pub fn open_csv() -> Option<PathBuf> {
        open_file(
            "Import YouTube subscriptions.csv",
            "CSV files (*.csv)\0*.csv\0All files (*.*)\0*.*\0\0",
        )
    }

    pub fn open_file(dialog_title: &str, filter_str: &str) -> Option<PathBuf> {
        let mut buf = vec![0u16; 1024];
        let filter: Vec<u16> = filter_str.encode_utf16().collect();
        let title = wide_z(dialog_title);
        let mut ofn = OpenFileNameW {
            l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
            hwnd_owner: std::ptr::null_mut(),
            h_instance: std::ptr::null_mut(),
            lpstr_filter: filter.as_ptr(),
            lpstr_custom_filter: std::ptr::null_mut(),
            n_max_cust_filter: 0,
            n_filter_index: 1,
            lpstr_file: buf.as_mut_ptr(),
            n_max_file: buf.len() as u32,
            lpstr_file_title: std::ptr::null_mut(),
            n_max_file_title: 0,
            lpstr_initial_dir: std::ptr::null(),
            lpstr_title: title.as_ptr(),
            flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
            n_file_offset: 0,
            n_file_extension: 0,
            lpstr_def_ext: std::ptr::null(),
            l_cust_data: 0,
            lpfn_hook: std::ptr::null(),
            lp_template_name: std::ptr::null(),
            pv_reserved: std::ptr::null_mut(),
            dw_reserved: 0,
            flags_ex: 0,
        };
        let ok = unsafe { GetOpenFileNameW(&mut ofn) };
        if ok == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
    }

    pub fn save_csv() -> Option<PathBuf> {
        let mut buf = vec![0u16; 1024];
        for (i, ch) in "subscriptions.csv".encode_utf16().enumerate() {
            buf[i] = ch;
        }
        let filter = filter_csv();
        let title = wide_z("Export subscriptions.csv");
        let ext = wide_z("csv");
        let mut ofn = OpenFileNameW {
            l_struct_size: std::mem::size_of::<OpenFileNameW>() as u32,
            hwnd_owner: std::ptr::null_mut(),
            h_instance: std::ptr::null_mut(),
            lpstr_filter: filter.as_ptr(),
            lpstr_custom_filter: std::ptr::null_mut(),
            n_max_cust_filter: 0,
            n_filter_index: 1,
            lpstr_file: buf.as_mut_ptr(),
            n_max_file: buf.len() as u32,
            lpstr_file_title: std::ptr::null_mut(),
            n_max_file_title: 0,
            lpstr_initial_dir: std::ptr::null(),
            lpstr_title: title.as_ptr(),
            flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
            n_file_offset: 0,
            n_file_extension: 0,
            lpstr_def_ext: ext.as_ptr(),
            l_cust_data: 0,
            lpfn_hook: std::ptr::null(),
            lp_template_name: std::ptr::null(),
            pv_reserved: std::ptr::null_mut(),
            dw_reserved: 0,
            flags_ex: 0,
        };
        let ok = unsafe { GetSaveFileNameW(&mut ofn) };
        if ok == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
    }
}

pub fn pick_open_csv() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        win_dialog::open_csv()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn pick_open_txt() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        win_dialog::open_file("Select Netscape cookies.txt", "Text files (*.txt)\0*.txt\0All files (*.*)\0*.*\0\0")
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn pick_save_csv() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        win_dialog::save_csv()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_takeout_csv_and_dedupes() {
        let csv = "\u{feff}Channel Id,Channel Url,Channel Title\r\n\
                   UCuAXFkgsw1L7xaCfnd5JJOw,http://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw,\"Rick, \"\"Official\"\"\"\r\n\
                   UCuAXFkgsw1L7xaCfnd5JJOw,http://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw,Duplicate\r\n\
                   UC_x5XG1OV2P6uZZ5FSM9Ttw,http://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw,Google for Developers\r\n\
                   not-an-id,https://example.com,Bad\r\n";
        let subs = parse_subscriptions_csv(csv);
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].channel_id, "UCuAXFkgsw1L7xaCfnd5JJOw");
        assert_eq!(subs[0].title, "Rick, \"Official\"");
        assert_eq!(subs[1].title, "Google for Developers");

        let exported = export_subscriptions_csv(&subs);
        let roundtrip = parse_subscriptions_csv(&exported);
        assert_eq!(roundtrip.len(), 2);
        assert_eq!(roundtrip[0].title, subs[0].title);
    }

    #[test]
    fn parses_headerless_ids() {
        let subs = parse_subscriptions_csv("UCuAXFkgsw1L7xaCfnd5JJOw\nUC_x5XG1OV2P6uZZ5FSM9Ttw,Devs\n");
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].title, "UCuAXFkgsw1L7xaCfnd5JJOw");
        assert_eq!(subs[1].title, "Devs");
    }
}
