//! Ordered notebook cell and output rendering (#227).

use serde_json::Value;
use verona_tools::result::{ToolContent, ToolError};

use super::{View, selected};

const MAX_IMAGES: usize = 20;

fn invalid(detail: &str) -> ToolError {
    ToolError::failed(format!("Invalid Jupyter notebook: {detail}"))
}

fn multiline(value: &Value) -> Result<String, ToolError> {
    if let Some(text) = value.as_str() {
        return Ok(text.to_owned());
    }
    let parts = value
        .as_array()
        .ok_or_else(|| invalid("expected text or an array of text fragments"))?;
    parts
        .iter()
        .map(|part| {
            part.as_str()
                .ok_or_else(|| invalid("non-string text fragment"))
        })
        .collect()
}

struct Output {
    blocks: Vec<ToolContent>,
    remaining: usize,
    image_budget: usize,
    images: usize,
    omitted_images: usize,
    truncated: bool,
}

impl Output {
    fn text(&mut self, text: &str) {
        let keep = text.floor_char_boundary(self.remaining.min(text.len()));
        if keep < text.len() {
            self.truncated = true;
            self.remaining = 0;
        } else {
            self.remaining -= keep;
        }
        if keep == 0 {
            return;
        }
        if let Some(ToolContent::Text { text: previous }) = self.blocks.last_mut() {
            previous.push_str(&text[..keep]);
        } else {
            self.blocks.push(ToolContent::text(&text[..keep]));
        }
    }

    fn display(&mut self, data: &Value) -> Result<(), ToolError> {
        for (media, legacy) in [("image/png", "png"), ("image/jpeg", "jpeg")] {
            if let Some(encoded) = data.get(media).or_else(|| data.get(legacy)) {
                if self.images == MAX_IMAGES || self.image_budget < 128 {
                    self.omitted_images += 1;
                    if let Some(caption) = data.get("text/plain").or_else(|| data.get("text")) {
                        self.text(&multiline(caption)?);
                    }
                    self.truncated = true;
                } else {
                    let encoded = multiline(encoded)?;
                    match crate::image::notebook_preview(&encoded, self.image_budget) {
                        Ok((block, size)) => {
                            self.blocks.push(block);
                            self.image_budget -= size;
                            self.images += 1;
                        }
                        Err(error) => {
                            self.text(&format!("[Image unavailable: {error}]\n"));
                            continue;
                        }
                    }
                }
                return Ok(());
            }
        }
        for key in ["text/plain", "text/markdown", "text"] {
            if let Some(value) = data.get(key) {
                self.text(&multiline(value)?);
                return Ok(());
            }
        }
        if let Some(value) = data.get("application/json") {
            self.text(&value.to_string());
        } else {
            let formats = data
                .as_object()
                .ok_or_else(|| invalid("display output has no MIME bundle"))?
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            self.text(&format!("[Rich output: {}]", formats.join(", ")));
        }
        Ok(())
    }

    fn result(&mut self, value: &Value) -> Result<(), ToolError> {
        let kind = value["output_type"]
            .as_str()
            .ok_or_else(|| invalid("output_type is missing"))?;
        self.text("\n");
        match kind {
            "stream" => {
                let name = value["name"]
                    .as_str()
                    .or(value["stream"].as_str())
                    .unwrap_or("stream");
                self.text(&format!("[{name}] "));
                self.text(&multiline(&value["text"])?);
            }
            "error" | "pyerr" => {
                self.text(&format!(
                    "[error] {}: {}",
                    value["ename"].as_str().unwrap_or("Error"),
                    value["evalue"].as_str().unwrap_or("")
                ));
                if let Some(lines) = value["traceback"].as_array() {
                    for line in lines {
                        self.text("\n");
                        self.text(
                            line.as_str()
                                .ok_or_else(|| invalid("invalid traceback line"))?,
                        );
                    }
                }
            }
            "display_data" | "execute_result" | "pyout" => {
                self.text(&format!("[{kind}] "));
                self.display(value.get("data").unwrap_or(value))?;
            }
            other => self.text(&format!("[Output type: {other}]")),
        }
        Ok(())
    }
}

pub(super) fn read(
    bytes: &[u8],
    offset: usize,
    limit: usize,
    max_text: usize,
) -> Result<View, ToolError> {
    let book: Value = serde_json::from_slice(bytes).map_err(|e| invalid(&e.to_string()))?;
    let cells: Vec<&Value> = match book["nbformat"].as_u64() {
        Some(4) => book["cells"]
            .as_array()
            .ok_or_else(|| invalid("missing cells"))?
            .iter()
            .collect(),
        Some(3) => {
            let mut cells = Vec::new();
            for sheet in book["worksheets"]
                .as_array()
                .ok_or_else(|| invalid("missing worksheets"))?
            {
                cells.extend(
                    sheet["cells"]
                        .as_array()
                        .ok_or_else(|| invalid("worksheet has no cells"))?,
                );
            }
            cells
        }
        _ => return Err(invalid("expected nbformat 3 or 4")),
    };
    let total = cells.len();
    let window = selected(total, offset, limit)?;
    let mut output = Output {
        blocks: vec![],
        remaining: max_text,
        image_budget: 3_500_000,
        images: 0,
        omitted_images: 0,
        truncated: false,
    };
    let mut returned = 0;
    if total == 0 {
        output.text("[Empty notebook]");
    }
    for index in window {
        if output.remaining == 0 {
            output.truncated = true;
            break;
        }
        let cell = cells[index];
        let kind = cell["cell_type"]
            .as_str()
            .ok_or_else(|| invalid("missing cell_type"))?;
        let header = format!("Cell {} of {total} ({kind})\n", index + 1);
        if returned > 0 {
            output.text("\n\n");
        }
        output.text(&header);
        let source = cell
            .get("source")
            .or_else(|| cell.get("input"))
            .ok_or_else(|| invalid("missing cell source"))?;
        output.text(&multiline(source)?);
        if let Some(results) = cell.get("outputs") {
            for result in results
                .as_array()
                .ok_or_else(|| invalid("outputs must be an array"))?
            {
                if output.remaining == 0 {
                    output.truncated = true;
                    break;
                }
                output.result(result)?;
            }
        }
        returned += 1;
    }
    if output.omitted_images > 0 {
        output.blocks.push(ToolContent::text(format!(
            "[{} notebook image outputs omitted at the image limit]",
            output.omitted_images
        )));
    }
    if output.truncated {
        output
            .blocks
            .push(ToolContent::text("[Notebook output was truncated]"));
    }
    Ok(View {
        content: output.blocks,
        total,
        returned,
        truncated: output.truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::prelude::{BASE64_STANDARD, Engine as _};
    use serde_json::json;

    #[test]
    fn worksheets_and_images_remain_in_order() {
        let mut image = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 3)
            .write_to(&mut image, image::ImageFormat::Png)
            .unwrap();
        let image = BASE64_STANDARD.encode(image.into_inner());
        let book = json!({"nbformat":3,"worksheets":[{"cells":[{"cell_type":"code","input":["plot()"],"outputs":[{"output_type":"pyout","png":image}]}]},{"cells":[{"cell_type":"raw","source":"next"}]}]});
        let got = read(book.to_string().as_bytes(), 1, 2, 2048).unwrap();
        assert_eq!(got.total, 2);
        let [
            ToolContent::Text { text: before },
            ToolContent::Image { media_type, .. },
            ToolContent::Text { text: after },
        ] = &got.content[..]
        else {
            panic!("unexpected notebook output: {:?}", got.content)
        };
        assert!(before.contains("plot()"));
        assert_eq!(*media_type, verona_types::MediaType::IMAGE_PNG);
        assert!(after.contains("Cell 2 of 2 (raw)\nnext"));
    }
    #[test]
    fn output_truncation_stays_on_a_character_boundary() {
        let book = json!({"nbformat":4,"cells":[{"cell_type":"raw","source":"🍵🍵🍵"}]});
        let result = read(book.to_string().as_bytes(), 1, 1, 20).unwrap();
        assert!(result.truncated);
        assert!(result.content[0].as_text().unwrap().len() <= 20);
        assert!(
            result
                .content
                .last()
                .unwrap()
                .as_text()
                .unwrap()
                .contains("truncated")
        );
    }
}
