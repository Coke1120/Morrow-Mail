use morrow_ipc_bridge::InvokeChannel;
use serde_json::{json, Value};
use std::fmt::Write;

pub const SAVE_UNAVAILABLE: &str = "Saving is disabled in the synthetic Windows fixture.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preview {
    Pending,
    Delivered,
    Ready,
}

#[derive(Default)]
pub struct ReceiptWindows {
    generation: u64,
    active: Option<Preview>,
    custom_pdf: Option<Vec<u8>>,
}

impl ReceiptWindows {
    pub fn start(&mut self) -> Option<u64> {
        self.start_inner(None)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn start_with_bytes(&mut self, pdf: Vec<u8>) -> Option<u64> {
        if pdf.is_empty() || pdf.len() > 8 * 1024 * 1024 {
            return None;
        }
        self.start_inner(Some(pdf))
    }

    fn start_inner(&mut self, pdf: Option<Vec<u8>>) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        self.generation = self.generation.checked_add(1)?;
        self.active = Some(Preview::Pending);
        self.custom_pdf = pdf;
        Some(self.generation)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn pdf_bytes(&self, id: u64) -> Option<&[u8]> {
        self.active
            .filter(|state| id == self.generation && *state == Preview::Ready)
            .and_then(|_| self.custom_pdf.as_deref())
    }

    pub fn status(&self, id: u64) -> Option<bool> {
        self.active
            .filter(|_| id == self.generation)
            .map(|state| state == Preview::Ready)
    }

    pub fn cancel(&mut self, id: u64) {
        if self.status(id).is_some() {
            self.active = None;
            self.custom_pdf = None;
        }
    }

    pub fn reply(&mut self, id: u64, command: InvokeChannel) -> Option<Value> {
        use InvokeChannel::*;
        let state = self.active.filter(|_| id == self.generation)?;
        Some(match command {
            ReceiptPdfBytes if state == Preview::Pending => {
                self.active = Some(Preview::Delivered);
                if let Some(bytes) = self.custom_pdf.as_deref() {
                    json!(encode_base64(bytes))
                } else {
                    json!(sample_pdf())
                }
            }
            ReceiptPdfBytes => Value::Null,
            ReceiptPdfReady if state != Preview::Pending => {
                self.active = Some(Preview::Ready);
                json!(true)
            }
            ReceiptPdfReady => json!(false),
            ReceiptPdfSave if state == Preview::Ready => json!({ "error": SAVE_UNAVAILABLE }),
            ReceiptPdfSave => json!({}),
            ReceiptPdfCancel => {
                self.cancel(id);
                Value::Null
            }
            _ => return None,
        })
    }
}

pub fn sample_pdf_len() -> usize {
    sample_pdf().len()
}

fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as u32;
        let b = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let c = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (a << 16) | (b << 8) | c;
        out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn sample_pdf() -> Vec<u8> {
    const CONTENT: &str = "BT /F1 18 Tf 36 120 Td (Synthetic Morrow Mail receipt) Tj ET\n";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 420 160] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_owned(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{CONTENT}endstream", CONTENT.len()),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = [0; 5];
    for (index, object) in objects.into_iter().enumerate() {
        offsets[index] = pdf.len();
        let number = index + 1;
        writeln!(pdf, "{number} 0 obj\n{object}\nendobj").unwrap();
    }
    let xref = pdf.len();
    pdf.push_str("xref\n0 6\n0000000000 65535 f \n");
    for offset in offsets {
        writeln!(pdf, "{offset:010} 00000 n ").unwrap();
    }
    write!(
        pdf,
        "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
    )
    .unwrap();
    pdf.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use InvokeChannel::*;

    #[test]
    fn cancel_retires_only_the_active_generation_and_restart_resets_readiness() {
        let mut previews = ReceiptWindows::default();
        let first = previews.start().unwrap();
        assert_eq!(previews.start(), None);
        assert_eq!(previews.reply(first, ReceiptPdfSave), Some(json!({})));
        assert_eq!(previews.reply(first, ReceiptPdfReady), Some(json!(false)));
        assert_eq!(
            previews.reply(first, ReceiptPdfBytes),
            Some(json!(sample_pdf()))
        );
        assert_eq!(previews.reply(first, ReceiptPdfBytes), Some(Value::Null));
        assert_eq!(previews.reply(first, ReceiptPdfReady), Some(json!(true)));
        assert_eq!(
            previews.reply(first, ReceiptPdfSave),
            Some(json!({ "error": SAVE_UNAVAILABLE }))
        );
        assert_eq!(previews.reply(first, ReceiptPdfCancel), Some(Value::Null));
        assert_eq!(previews.reply(first, ReceiptPdfBytes), None);
        let second = previews.start().unwrap();
        assert_ne!(first, second);
        for channel in [
            ReceiptPdfBytes,
            ReceiptPdfReady,
            ReceiptPdfSave,
            ReceiptPdfCancel,
        ] {
            assert_eq!(previews.reply(first, channel), None);
        }
        previews.cancel(first);
        assert_eq!(previews.status(second), Some(false));
        assert!(previews.reply(second, ReceiptPdfBytes).is_some());
        previews.cancel(second);
        assert_eq!(previews.status(second), None);
    }

    #[test]
    fn sample_pdf_is_bounded_with_exact_cross_references() {
        let pdf = String::from_utf8(sample_pdf()).unwrap();
        assert_eq!(sample_pdf_len(), pdf.len());
        assert!(pdf.starts_with("%PDF-1.4\n") && pdf.len() < 1024);
        let xref: usize = pdf
            .split_once("startxref\n")
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        let mut entries = pdf[xref..].lines();
        assert_eq!(entries.next(), Some("xref"));
        assert_eq!(entries.next(), Some("0 6"));
        assert_eq!(entries.next(), Some("0000000000 65535 f "));
        for (number, entry) in entries.take(5).enumerate() {
            let offset: usize = entry[..10].parse().unwrap();
            assert!(pdf[offset..].starts_with(&format!("{} 0 obj\n", number + 1)));
        }
    }
}
