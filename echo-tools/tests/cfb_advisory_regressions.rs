#![cfg(feature = "media")]

use calamine::{Reader, Xls, XlsError, Xlsx};
use std::error::Error;
use std::io::{Cursor, ErrorKind};

fn malformed_cfb(bytes: &[u8]) -> Result<ErrorKind, Box<dyn Error>> {
    match Xls::new(Cursor::new(bytes)) {
        Err(XlsError::Cfb(error)) => error
            .source()
            .and_then(|cause| cause.downcast_ref::<std::io::Error>())
            .map(std::io::Error::kind)
            .ok_or_else(|| format!("expected a malformed compound file, got {error}").into()),
        Err(other) => Err(format!("expected a CFB error, got {other}").into()),
        Ok(_) => Err("malformed compound file unexpectedly accepted".into()),
    }
}

/// Calamine 0.40 拒绝截断的复合文件，不能继续展示不完整内容。
#[test]
fn cfb_short_directory_reports_truncation() -> Result<(), Box<dyn Error>> {
    let bytes = include_bytes!("fixtures/cfb-advisory/cfb_dir_short_chunk_panic.xls");
    assert_eq!(malformed_cfb(bytes)?, ErrorKind::UnexpectedEof);
    Ok(())
}

/// 循环 DIFAT 样本的头部已经无效，解析器必须在展开扇区链前拒绝。
#[test]
fn cfb_cyclic_difat_returns_error() -> Result<(), Box<dyn Error>> {
    let bytes = include_bytes!("fixtures/cfb-advisory/cfb_difat_oom.xls");
    assert_eq!(malformed_cfb(bytes)?, ErrorKind::InvalidData);
    Ok(())
}

#[test]
fn intact_workbook_keeps_sheet_and_cell() -> Result<(), Box<dyn Error>> {
    let mut original = rust_xlsxwriter::Workbook::new();
    original
        .add_worksheet()
        .set_name("Sheet1")?
        .write_string(0, 0, "完整工作簿")?;
    let mut workbook = Xlsx::new(Cursor::new(original.save_to_buffer()?))?;
    assert_eq!(workbook.sheet_names(), vec!["Sheet1"]);
    let sheet = workbook.worksheet_range("Sheet1")?;
    assert_eq!(
        sheet.get_value((0, 0)),
        Some(&calamine::Data::String("完整工作簿".into()))
    );
    Ok(())
}
