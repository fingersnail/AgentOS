//! Assignment delivery and region snapshots can be used independently of a program stream.
use super::*;
use super::work::new_slot;
use iface_environment::{Region, Target, TargetKind};
use web_agent_services::program::{bind_input, input_region};

pub(super) const DECLARE: CallSpec = CallSpec {
    name: "work.declare_delivery",
    description: "收到直接点名委托时，先声明交付方式。计算输入数据得到结果用 compute，其余用 ordinary。",
    parameters: &[
        ("mode", ValueType::Text, "compute、mixed（计算和普通文件共同交付）或 ordinary"),
        (
            "outputs",
            ValueType::Text,
            "结果文件或目录的 JSON 绝对路径数组。普通委托交付整个工作区改动时用 []；选择具体路径时，列入就地修改的文件和程序生成的交付物，可在交接前用同一模式追加。纯数值计算用 []",
        ),
    ],
    returns: &[],
};

pub(super) const BUFFER: CallSpec = CallSpec {
    name: "work.buffer",
    description: "在本委托环境创建一个命名的可写内存区域，用 UTF-8 文本初始化，其余填零，返回容量。可用于消息内的数据、计算结果和临时空间。附件已经有可直接使用的区域名。",
    parameters: &[
        ("name", ValueType::Text, "新的区域名，例如 logs 或 scratch"),
        ("text", ValueType::Text, "初始文本。空串表示全零"),
        (
            "capacity",
            ValueType::U64,
            "字节容量，0 表示取文本的 UTF-8 长度",
        ),
    ],
    returns: &[ValueType::U64],
};

pub(super) const SAVE: CallSpec = CallSpec {
    name: "work.save",
    description: "把工作区域的前 length 个字节保存为委托文件。文件保存调用时的原始字节，工作区域可继续复用。length 可取计算返回的长度。",
    parameters: &[
        ("region", ValueType::Text, "已绑定的结果区域名"),
        ("length", ValueType::U64, "结果的实际字节数，从区域起点计算"),
        ("path", ValueType::Text, "委托环境中的绝对文件路径"),
    ],
    returns: &[ValueType::U64],
};

impl Desk {
    pub(super) fn save_region(
        &self,
        view: &ObjectId,
        name: &str,
        length: u64,
        path: &str,
    ) -> Result<CallOutcome, String> {
        if !path.strip_prefix('/').is_some_and(valid_file_path) {
            return Err("请输入有效的绝对文件路径".into());
        }
        self.publish_snapshot(view, path, self.region_bytes(view, name, length)?, bind_input)?;
        Ok(CallOutcome::Returned(vec![Value::U64(length)]))
    }

    pub(super) fn region_bytes(&self, view: &ObjectId, name: &str, length: u64) -> Result<Vec<u8>, String> {
        let slot = self.env.find(view, name).map_err(err)?;
        let Target::Region(region) = self.env.resolve(view, slot).map_err(err)?.target else {
            return Err("源绑定不是内存区域".into());
        };
        if length > region.length {
            return Err("输出长度超过区域容量".into());
        }
        // Publish a snapshot so later writes to scratch space cannot change an
        // earlier result, even when the same worker exports several files.
        let size = usize::try_from(length).map_err(err)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(err)?;
        bytes.resize(size, 0);
        self.env
            .read_region(view, slot, 0, &mut bytes)
            .map_err(err)?;
        Ok(bytes)
    }

    pub(super) fn publish_snapshot(
        &self,
        destination: &ObjectId,
        path: &str,
        bytes: Vec<u8>,
        bind: fn(&dyn Environments, &ObjectId, &str, Region) -> Result<(), String>,
    ) -> Result<ObjectVersion, String> {
        let output = input_region(self.objects.as_ref(), bytes)?;
        if let Err(error) = bind(self.env.as_ref(), destination, path, output.clone()) {
            self.objects.delete(&output.object).map_err(err)?;
            return Err(error);
        }
        self.env.boundary(destination).map_err(err)?;
        Ok(self.env.mapping_pin(&output.object).map_err(err)?.source)
    }

    pub(super) fn create_buffer(
        &self,
        view: &ObjectId,
        name: &str,
        text: &str,
        capacity: u64,
    ) -> Result<CallOutcome, String> {
        let size = if capacity == 0 {
            text.len()
        } else {
            usize::try_from(capacity).map_err(err)?
        };
        if text.len() > size {
            return Err("容量小于初始文本的 UTF-8 长度".into());
        }
        let slot = new_slot(&*self.env, view, name, TargetKind::Region)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(err)?;
        bytes.extend_from_slice(text.as_bytes());
        bytes.resize(size, 0);
        let region = input_region(self.objects.as_ref(), bytes)?;
        if let Err(error) = self.env.bind(view, slot, Target::Region(region.clone())) {
            self.objects.delete(&region.object).map_err(err)?;
            return Err(err(error));
        }
        Ok(CallOutcome::Returned(vec![Value::U64(size as u64)]))
    }
}
