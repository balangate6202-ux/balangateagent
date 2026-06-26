//! 契约①:模型在【粗能力轴】上声明意图。轴是 Kernel 暴露给模型的唯一能力词表——
//! 故意不是具体 tool、不是 risk 等级;细粒度由 Kernel 私有裁决(见 spec C.1)。

use serde::{Deserialize, Serialize};

/// 暴露给模型声明意图的粗能力轴。受控枚举:序列化名固定,模型不能自造标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityAxis {
    Read,
    Write,
    Network,
    Compute,
}

/// 模型在意图步产出的结构化信号(纯请求/内容,Kernel 处置)。
#[derive(Clone, Debug, Deserialize)]
pub struct IntentSignal {
    pub summary: String,
    /// 只能取自受控枚举;空 = trivial(不触发检索,见 spec B.3)。
    pub required_capabilities: Vec<CapabilityAxis>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_required_axes_from_controlled_vocab() {
        let v = json!({"summary": "查行业板块", "required_capabilities": ["Read", "Network"]});
        let sig: IntentSignal = serde_json::from_value(v).unwrap();
        assert_eq!(sig.required_capabilities, vec![CapabilityAxis::Read, CapabilityAxis::Network]);
    }

    #[test]
    fn empty_required_means_trivial() {
        let v = json!({"summary": "只是聊天", "required_capabilities": []});
        let sig: IntentSignal = serde_json::from_value(v).unwrap();
        assert!(sig.required_capabilities.is_empty());
    }

    #[test]
    fn rejects_axis_outside_vocab() {
        // controlled vocab: model cannot invent labels like "need_file_access"
        let v = json!({"summary": "x", "required_capabilities": ["need_file_access"]});
        assert!(serde_json::from_value::<IntentSignal>(v).is_err());
    }
}
