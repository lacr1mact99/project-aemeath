//! Bộ lọc dữ liệu gửi model (FR-033): che mọi đoạn trùng (không phân biệt hoa thường) với văn bản đã gõ,
//! giá trị tham số, giá trị bí mật. Áp cho mọi request và cho câu trả lời trước khi ghi log/phát sự kiện.

pub const MASK: &str = "‹đã ẩn›";
const MIN_CHARS: usize = 3;

#[derive(Clone, Default)]
pub struct Redactor {
    needles: Vec<Vec<char>>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Redactor({} values)", self.needles.len())
    }
}

fn lower(s: &str) -> Vec<char> {
    s.chars().flat_map(char::to_lowercase).collect()
}

impl Redactor {
    /// `plain`: văn bản đã gõ + giá trị tham số — chuỗi < 3 ký tự bị bỏ qua (miễn trừ có chủ đích).
    /// `secrets`: luôn che, bất kể độ dài.
    pub fn new<'a>(plain: impl IntoIterator<Item = &'a str>, secrets: impl IntoIterator<Item = &'a str>) -> Redactor {
        let plain = plain.into_iter().filter(|s| s.trim().chars().count() >= MIN_CHARS);
        let mut needles: Vec<Vec<char>> = plain.chain(secrets).filter(|s| !s.is_empty()).map(lower).collect();
        needles.sort_by_key(|n| std::cmp::Reverse(n.len()));
        needles.dedup();
        Redactor { needles }
    }

    pub fn apply(&self, s: &str) -> String {
        if self.needles.is_empty() {
            return s.to_owned();
        }
        let orig: Vec<char> = s.chars().collect();
        let low: Vec<Vec<char>> = orig.iter().map(|c| c.to_lowercase().collect()).collect();
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        while i < orig.len() {
            match self.needles.iter().find_map(|n| match_len(&low[i..], n)) {
                Some(len) => {
                    out.push_str(MASK);
                    i += len;
                }
                None => {
                    out.push(orig[i]);
                    i += 1;
                }
            }
        }
        out
    }
}

/// Số ký tự gốc khớp `needle` (đã hạ chữ thường) tính từ đầu `hay`.
fn match_len(hay: &[Vec<char>], needle: &[char]) -> Option<usize> {
    let mut used = 0;
    let mut k = 0;
    while k < needle.len() {
        let c = hay.get(used)?;
        if needle.get(k..k + c.len())? != c.as_slice() {
            return None;
        }
        k += c.len();
        used += 1;
    }
    Some(used)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_case_insensitive_and_keeps_short_plain() {
        let r = Redactor::new(["khach-hang-abc", "ab", ""], ["S3cret!xyz", "x"]);
        assert_eq!(r.apply("Hoá đơn KHACH-HANG-ABC - s3CRET!XYZ"), format!("Hoá đơn {MASK} - {MASK}"));
        assert_eq!(r.apply("tab"), "tab");
        assert_eq!(r.apply("box"), format!("bo{MASK}"));
        assert_eq!(Redactor::new(["Đơn hàng"], []).apply("ĐƠN HÀNG 7"), format!("{MASK} 7"));
        assert_eq!(Redactor::default().apply("abc"), "abc");
    }
}
