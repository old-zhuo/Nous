//! Exercise the same ID-scoped attachment interface used by the agent.
use nous::attachments::{self, Attachment};
use serde_json::{Value, json};
use std::io::Write;

async fn pages(a: Attachment, unit: &str, limit: usize) -> anyhow::Result<Vec<Value>> {
    let mut rows = vec![];
    let mut offset = 0;
    loop {
        let request = json!({"id":a.id,"unit":unit,"offset":offset,"limit":limit});
        let response =
            attachments::execute(std::slice::from_ref(&a), "read_attachment", request).await?;
        assert!(response.len() <= 48_000);
        let page: Value = serde_json::from_str(&response)?;
        let items = page["items"].as_array().unwrap();
        for item in items {
            assert_eq!(item["offset"], rows.len());
            rows.push(item.clone());
        }
        let Some(next) = page["next"].as_u64() else {
            break;
        };
        assert!(next > offset && next < 100_000);
        offset = next;
    }
    Ok(rows)
}

#[tokio::test]
async fn styles_cascade_with_direct_overrides_and_page_geometry() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("template.docx");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path)?);
    for (key, xml) in [
        (
            "word/numbering.xml",
            r#"<w:numbering><w:abstractNum w:abstractNumId="5"><w:lvl w:ilvl="0"><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/></w:lvl></w:abstractNum><w:num w:numId="7"><w:abstractNumId w:val="5"/></w:num></w:numbering>"#,
        ),
        (
            "word/styles.xml",
            r#"<w:styles>
        <w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Serif" w:eastAsia="中文字体"/></w:rPr></w:rPrDefault></w:docDefaults>
        <w:style w:styleId="normal" w:type="paragraph" w:default="1"><w:rPr><w:b/><w:sz w:val="22"/></w:rPr></w:style>
        <w:style w:styleId="title"><w:basedOn w:val="normal"/><w:pPr><w:jc w:val="center"/></w:pPr></w:style>
        <w:style w:styleId="em"><w:rPr><w:i/></w:rPr></w:style></w:styles>"#,
        ),
        (
            "word/document.xml",
            r#"<w:document><w:body><w:p><w:pPr><w:pStyle w:val="title"/><w:spacing w:before="120"/><w:numPr><w:numId w:val="7"/></w:numPr></w:pPr>
        <w:r><w:rPr><w:b w:val="0"/><w:sz w:val="35"/><w:rFonts w:ascii="Other"/></w:rPr><w:t>简</w:t></w:r>
        <w:r><w:rPr><w:rStyle w:val="em"/><w:color w:val="336699"/></w:rPr><w:t>历</w:t></w:r></w:p>
        <w:tbl><w:tr><w:tc><w:tcPr><w:shd w:fill="CCAABB"/></w:tcPr><w:p><w:r><w:t>文本</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
        <w:p><w:r><mc:AlternateContent><mc:Choice><w:txbxContent><w:p><w:r><w:t>Box</w:t></w:r></w:p></w:txbxContent></mc:Choice>
        <mc:Fallback><w:t>Duplicate</w:t></mc:Fallback></mc:AlternateContent></w:r></w:p>
        <w:sectPr><w:pgSz w:w="11000"/><w:pgMar w:left="1600"/></w:sectPr></w:body></w:document>"#,
        ),
    ] {
        zip.start_file(key, zip::write::SimpleFileOptions::default())?;
        zip.write_all(xml.as_bytes())?;
    }
    drop(zip.finish()?);
    let file = attachments::select(&path)?;
    let text = pages(file.clone(), "paragraph", 2).await?;
    assert_eq!(text[0]["text"], "简历");
    assert_eq!(text[0]["style"]["size_pt"], 17.5);
    assert!(attachments::metadata(std::slice::from_ref(&file)).contains("unit=layout"));
    let lines = pages(file, "layout", 1).await?;
    assert_eq!(lines[0]["layout"]["margins_twips"]["left"], "1600");
    let title = &lines[1]["style"];
    assert_eq!(title["numbering"]["lvlText"], "%1.");
    assert_eq!(title["bold"], false);
    assert_eq!(title["font"]["eastAsia"], "中文字体");
    assert_eq!(title["font"]["ascii"], "Other");
    assert_eq!(title["align"], "center");
    assert_eq!(lines[2]["style"]["italic"], true);
    assert_eq!(lines[2]["style"]["bold"], true);
    assert_eq!(lines[2]["style"]["color"], "336699");
    assert_eq!(lines[3]["cell_style"]["cell_fill"]["fill"], "CCAABB");
    assert_eq!(lines[4]["textbox"], true);
    assert!(!json!(lines).to_string().contains("Duplicate"));
    for ext in ["wps", "wpt", "dotx", "docm"] {
        let other = path.with_extension(ext);
        std::fs::copy(&path, &other)?;
        assert_eq!(
            pages(attachments::select(&other)?, "layout", 100).await?,
            lines
        );
    }
    Ok(())
}

#[tokio::test]
async fn cyclic_word_styles_fail_with_a_bounded_error() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("cyclic.dotx");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&path)?);
    for (key, xml) in [
        (
            "word/styles.xml",
            r#"<w:styles><w:style w:styleId="a"><w:basedOn w:val="b"/></w:style>
            <w:style w:styleId="b"><w:basedOn w:val="a"/></w:style></w:styles>"#,
        ),
        (
            "word/document.xml",
            r#"<w:document><w:body><w:p><w:pPr><w:pStyle w:val="a"/></w:pPr>
            <w:r><w:t>loop</w:t></w:r></w:p></w:body></w:document>"#,
        ),
    ] {
        zip.start_file(key, zip::write::SimpleFileOptions::default())?;
        zip.write_all(xml.as_bytes())?;
    }
    drop(zip.finish()?);
    let err = pages(attachments::select(&path)?, "layout", 1)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("Word style inheritance"),
        "{err:#}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "local Word fixture supplied explicitly via NOUS_WORD_SAMPLE"]
async fn local_word_layout_counters() -> anyhow::Result<()> {
    let sample = std::path::PathBuf::from(
        std::env::var_os("NOUS_WORD_SAMPLE").expect("provide local fixture"),
    );
    let a = attachments::select(&sample)?;
    let text = pages(a.clone(), "paragraph", 150).await?;
    let layout = pages(a, "layout", 150).await?;
    assert!(layout.iter().any(|r| r["style"]["size_pt"].is_number()));
    assert!(layout.iter().any(|r| r["layout"]["page_twips"].is_object()));
    let count = |key: &str| text.iter().filter(|p| !p["style"][key].is_null()).count();
    println!("resolved_list_patterns={}", count("numbering"));
    println!(
        "paragraphs={} runs={} sections={} numbered={} with_size={} with_spacing={} with_border={} textboxes={}",
        text.len(),
        layout.iter().filter(|r| r["run"].is_number()).count(),
        layout.iter().filter(|r| r["section"].is_number()).count(),
        count("numId"),
        count("size_pt"),
        count("spacing"),
        count("pBdr_bottom"),
        text.iter().filter(|r| r["textbox"] == true).count()
    );
    Ok(())
}
