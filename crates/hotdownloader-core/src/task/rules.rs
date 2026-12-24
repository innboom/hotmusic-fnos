use std::path::Path;

use serde_json::Value;

use super::contract::QualityItem;
use crate::download::path::map_decrypted_extension;

/// 从设置快照提取的任务策略。创建和重试共用同一套规则，避免前端各自实现。
pub struct TaskRules {
    pub auto_downgrade: bool,
    pub quality_order: Vec<String>,
    pub disabled_qualities: Vec<String>,
    pub excluded_extensions: Vec<String>,
    pub duplicate_strategy: String,
}

impl TaskRules {
    pub fn from_settings(settings: &Value) -> Self {
        let default_order = [
            "超清母带",
            "沉浸环绕声",
            "高清环绕声",
            "臻品母带",
            "臻品全景声 7.1.4",
            "臻品全景声 5.1",
            "臻品全景声",
            "hires",
            "flac",
            "ape",
            "320kmp3",
            "128kmp3",
            "300kogg",
            "192kogg",
            "100kogg",
            "96kogg",
            "192kaac",
            "96kaac",
            "48kaac",
        ];
        // 用户可能保存了旧版或重复的品质值：只保留已知值，去重后补齐默认顺序。
        // 这样新增品质不会让旧设置失效，也不会改变用户已指定的相对顺序。
        let mut quality_order = Vec::new();
        if let Some(items) = settings["qualityDowngradeOrder"].as_array() {
            for quality in items.iter().filter_map(|v| v.as_str()) {
                if default_order.contains(&quality) && !quality_order.iter().any(|q| q == quality) {
                    quality_order.push(quality.to_string());
                }
            }
        }
        for quality in default_order {
            if !quality_order.iter().any(|q| q == quality) {
                quality_order.push(quality.to_string());
            }
        }
        let disabled_qualities = settings["disabledQualities"]
            .as_array()
            .map(|items| {
                let mut out = Vec::new();
                for q in items.iter().filter_map(|v| v.as_str()) {
                    if default_order.contains(&q) && !out.iter().any(|x| x == q) {
                        out.push(q.to_string());
                    }
                }
                out
            })
            .unwrap_or_default();

        let excluded_extensions = settings["excludedExtensions"]
            .as_array()
            .map(|items| {
                let mut out = Vec::new();
                for ext in items.iter().filter_map(|v| v.as_str()) {
                    let norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
                    if !norm.is_empty() && !out.contains(&norm) {
                        out.push(norm);
                    }
                }
                out
            })
            .unwrap_or_default();

        Self {
            auto_downgrade: settings["autoDowngrade"].as_bool().unwrap_or(true),
            quality_order,
            disabled_qualities,
            excluded_extensions,
            duplicate_strategy: settings["duplicateStrategy"]
                .as_str()
                .unwrap_or("ask")
                .to_string(),
        }
    }

    pub fn is_extension_allowed(&self, item: &QualityItem) -> bool {
        if self.excluded_extensions.is_empty() {
            return true;
        }
        let raw_ext = Path::new(&item.filename)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .unwrap_or_default();
        if raw_ext.is_empty() {
            return true;
        }
        let out_ext = map_decrypted_extension(&raw_ext);
        !self
            .excluded_extensions
            .iter()
            .any(|ex| ex == &raw_ext || ex == out_ext)
    }

    pub fn initial_quality<'a>(
        &self,
        desired: &str,
        available: &'a [QualityItem],
    ) -> Option<&'a QualityItem> {
        // 首次创建任务的品质选择：
        // 1. 歌曲提供目标品质且其文件后缀未被排除时直接使用；
        // 2. 缺失（或后缀被排除）且允许降级时，从用户顺序中目标品质的下一项开始找；
        // 3. 目标不在顺序表、或后续没有歌曲实际提供的品质时返回 None。
        // 因此品质、filename、size 始终来自同一个 QualityItem。
        if let Some(item) = available
            .iter()
            .find(|q| q.quality == desired && self.is_extension_allowed(q))
        {
            return Some(item);
        }
        if !self.auto_downgrade {
            return None;
        }
        self.next_quality(desired, available)
    }

    pub fn next_quality<'a>(
        &self,
        current: &str,
        available: &'a [QualityItem],
    ) -> Option<&'a QualityItem> {
        // 从当前品质之后查找，跳过被禁用档位、被排除后缀或歌曲不提供的品质，绝不回头升级。
        // 若当前品质不在规则表中，不猜测顺序，交由调用方返回明确错误。
        let current_index = self.quality_order.iter().position(|q| q == current)?;
        self.quality_order[current_index + 1..]
            .iter()
            .filter(|quality| !self.disabled_qualities.iter().any(|d| d == *quality))
            .find_map(|quality| {
                available
                    .iter()
                    .find(|item| &item.quality == quality && self.is_extension_allowed(item))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qualities() -> Vec<QualityItem> {
        vec![
            QualityItem {
                quality: "flac".into(),
                filename: "a.flac".into(),
                size: 12,
            },
            QualityItem {
                quality: "320kmp3".into(),
                filename: "a.mp3".into(),
                size: 8,
            },
        ]
    }

    #[test]
    fn initial_selection_only_downgrades_after_requested_quality() {
        let rules = TaskRules::from_settings(&serde_json::json!({}));
        assert_eq!(
            rules
                .initial_quality("hires", &qualities())
                .unwrap()
                .quality,
            "flac"
        );
        assert!(rules.initial_quality("128kmp3", &qualities()).is_none());
    }

    #[test]
    fn retry_uses_matching_filename_and_size() {
        let rules = TaskRules::from_settings(&serde_json::json!({}));
        let available = qualities();
        let next = rules.next_quality("flac", &available).unwrap();
        assert_eq!(
            (&next.quality[..], &next.filename[..], next.size),
            ("320kmp3", "a.mp3", 8)
        );
    }

    #[test]
    fn skips_disabled_qualities_and_excluded_extensions_including_decrypted_mapping() {
        let available = vec![
            QualityItem {
                quality: "hires".into(),
                filename: "RSM1abc.mflac".into(),
                size: 50,
            },
            QualityItem {
                quality: "ape".into(),
                filename: "A000abc.ape".into(),
                size: 35,
            },
            QualityItem {
                quality: "192kogg".into(),
                filename: "O6M0abc.mgg".into(),
                size: 10,
            },
            QualityItem {
                quality: "320kmp3".into(),
                filename: "M800abc.mp3".into(),
                size: 12,
            },
        ];

        // 禁用 hires 档位，并排除 .ape 与 .ogg（.mgg 解密后为 .ogg，也应一并排除），按自定义顺序最终应落到 320kmp3
        let rules = TaskRules::from_settings(&serde_json::json!({
            "qualityDowngradeOrder": ["臻品母带", "hires", "ape", "192kogg", "320kmp3"],
            "disabledQualities": ["hires"],
            "excludedExtensions": ["ape", "ogg"]
        }));
        let picked = rules.initial_quality("臻品母带", &available).unwrap();
        assert_eq!(picked.quality, "320kmp3");

        // 若单独排除加密源 .mflac，则 .mflac 应被跳过，而明文 .flac 不受影响
        let rules_no_mflac = TaskRules::from_settings(&serde_json::json!({
            "excludedExtensions": ["mflac"]
        }));
        assert!(rules_no_mflac.initial_quality("hires", &available[..1]).is_none());
    }
}
