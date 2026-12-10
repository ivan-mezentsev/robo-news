use anyhow::{ensure, Context, Result};
use serde::de::IgnoredAny;
use std::ops::Range;

const NEWS: &str = "__NEWS__";
const PROMPT: &str = "__PROMPT__";

#[derive(Debug)]
pub(super) struct RequestTemplate {
    prompt: String,
    data: String,
    slots: Vec<(Range<usize>, String)>,
}

impl RequestTemplate {
    pub(super) fn parse(prompt: String, data: String) -> Result<Self> {
        ensure!(
            prompt.contains(NEWS),
            "AI_PROVIDER_ILLUSTRATOR_PROMPT must contain {NEWS}"
        );
        // Validate the entire document without building a recursive Value or rounding numbers.
        serde_json::from_str::<IgnoredAny>(&data)
            .context("Invalid AI_PROVIDER_ILLUSTRATOR_DATA JSON")?;
        let mut slots = Vec::new();
        let mut offset = 0;
        while let Some(relative) = data[offset..].find('"') {
            let start = offset + relative;
            let mut strings =
                serde_json::Deserializer::from_str(&data[start..]).into_iter::<String>();
            let value = strings
                .next()
                .expect("at opening quote")
                .context("Invalid string in AI_PROVIDER_ILLUSTRATOR_DATA")?;
            offset = start + strings.byte_offset();
            // In validated JSON only object keys are followed by a colon.
            if value.contains(PROMPT) && !data[offset..].trim_start().starts_with(':') {
                slots.push((start..offset, value));
            }
        }
        ensure!(
            !slots.is_empty(),
            "AI_PROVIDER_ILLUSTRATOR_DATA must contain {PROMPT} in a string value"
        );
        Ok(Self {
            prompt,
            data,
            slots,
        })
    }

    pub(super) fn render(&self, news: &str) -> Result<String, serde_json::Error> {
        let prompt = self.prompt.replace(NEWS, news);
        let mut body = String::with_capacity(self.data.len());
        let mut offset = 0;
        for (range, value) in &self.slots {
            body.push_str(&self.data[offset..range.start]);
            body.push_str(&serde_json::to_string(&value.replace(PROMPT, &prompt))?);
            offset = range.end;
        }
        body.push_str(&self.data[offset..]);
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_in_values_only_and_preserves_input_literally() {
        let data = r#"{"__PROMPT__" : [ {"nested":"pre __PROMPT__ post"}, "\u005f_PROMPT____PROMPT__" ], "n":987654321098765432109876543210, "extra":[false,null,1.2300e+999]}"#;
        let tpl = RequestTemplate::parse("__NEWS__ / __NEWS__!".into(), data.into()).unwrap();
        let news = "<q>\"\\\n\t🦀 __PROMPT__ __NEWS__</q>";
        let prompt = format!("{news} / {news}!");
        let expected = data
            .replace(
                "\"pre __PROMPT__ post\"",
                &serde_json::to_string(&format!("pre {prompt} post")).unwrap(),
            )
            .replace(
                r#""\u005f_PROMPT____PROMPT__""#,
                &serde_json::to_string(&prompt.repeat(2)).unwrap(),
            );
        assert_eq!(tpl.render(news).unwrap(), expected);
        assert_ne!(tpl.render("another item").unwrap(), expected);
    }

    #[test]
    fn marker_can_end_the_prompt_or_be_the_entire_root_value() {
        let tpl =
            RequestTemplate::parse("prefix __NEWS__".into(), r#""__PROMPT__""#.into()).unwrap();
        assert_eq!(tpl.render("end").unwrap(), r#""prefix end""#);
    }

    #[test]
    fn rejects_missing_markers_and_malformed_json() {
        assert!(RequestTemplate::parse("fixed".into(), r#""__PROMPT__""#.into()).is_err());
        for bad in [
            r#"{"__PROMPT__":null}"#,
            r#"["__PROMPT__",]"#,
            r#"["__PROMPT__"] true"#,
            r#"["__PROMPT__",01]"#,
            r#"["__PROMPT__","\uD800"]"#,
        ] {
            assert!(
                RequestTemplate::parse(NEWS.into(), bad.into()).is_err(),
                "{bad}"
            );
        }
    }
}
