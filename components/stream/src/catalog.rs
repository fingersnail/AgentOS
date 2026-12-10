use iface_environment::{
    CallSpec,
    ValueType::{self, *},
};

type Param = (&'static str, ValueType, &'static str);
const ENV: Param = ("environment", Object, "解析区域和接口名的环境 ID");
const FLOW: Param = ("flow", Object, "被操作的程序流 ID");
const ACTIVITY: Param = ("activity", Object, "stream.start 返回的活动 ID");
const FRAGMENT: Param = ("fragment", Bytes, "边的来源片段，32 字节 SHA-256");
const EXIT: Param = ("exit", U64, "来源片段内按 .exit 声明顺序从 0 开始的出口号");
const POINT: Param = ("observation", Object, "标识观测点的对象 ID");
const REGION: Param = ("name", Text, "活动当前环境中的区域名");
const OFFSET: Param = ("offset", U64, "相对区域起点的字节偏移");
const TRIAL_FLOW: Param = ("trial_flow", Object, "stream.trial.fork 返回的副本流");
const TRIAL_ENV: Param = ("trial_environment", Object, "同一次派生返回的写时复制环境");
const TRIAL_ACTIVITY: Param = ("trial_activity", Object, "同一次派生返回的活动");

pub const STREAM_CALLS: &[CallSpec] = &[
    CallSpec {
        name: "stream.reply.values",
        parameters: &[
            ACTIVITY,
            ("request", Object, "待回复的请求 ID"),
            (
                "values",
                Text,
                "按签名排列的 Value JSON 数组，例如 [{\"U64\":3},{\"I64\":-1}]，无返回值用 []",
            ),
        ],
        returns: &[],
        description: "按接口签名交付所有返回值并唤醒活动，成功返回空。调用 Agent、请求和各值类型必须匹配。",
    },
    CallSpec {
        name: "stream.observe.region",
        parameters: &[
            FLOW,
            POINT,
            FRAGMENT,
            EXIT,
            REGION,
            OFFSET,
            ("length", U64, "采样字节数"),
        ],
        returns: &[],
        description: "在指定出口登记区域采样，经过时将指定范围的字节放入观测事件。无效出口、区域、范围或重复 ID 会失败。",
    },
    CallSpec {
        name: "stream.describe",
        parameters: &[ACTIVITY],
        returns: &[Text],
        description: "读取活动当前的执行摘要，返回文本。代码缺失、环境缺失或片段错误处给出与事件相同的摘要和修复参数。未知活动或载体正持有帧时失败。",
    },
    CallSpec {
        name: "stream.repair.at",
        parameters: &[ACTIVITY, ("entry", Bytes, "替代片段的32字节哈希")],
        returns: &[],
        description: "保留故障活动的帧，从新提交的替代片段恢复。成功返回空，活动未发生故障或哈希无效时失败。",
    },
    CallSpec {
        name: "stream.isa",
        parameters: &[],
        returns: &[Text],
        description: "读取 指令集速查，返回含完整片段示例的 UTF-8 文本。此调用不接受参数。",
    },
    CallSpec {
        name: "stream.submit",
        parameters: &[ENV, ("text", Text, "从 .entry 声明开始的完整片段源码")],
        returns: &[Bytes],
        description: "在指定环境验证并翻译片段，返回 32 字节内容哈希。缺少的名字声明为开放项。校验和翻译失败返回源文哈希、行、列、指令、原因及修复方法。",
    },
    CallSpec {
        name: "stream.create",
        parameters: &[
            (
                "entry",
                Bytes,
                "已提交入口的 32 字节哈希，或空数组以创建只有开放出口 0 的入口",
            ),
            ENV,
        ],
        returns: &[Object],
        description: "创建程序流并返回流 ID。可先创建空入口，等代码缺失时补边。未知哈希、长度错误或无效环境会失败。",
    },
    CallSpec {
        name: "stream.start",
        parameters: &[FLOW, ENV],
        returns: &[Object],
        description: "在给定环境以调用 Agent 身份启动程序流，返回子活动 ID。活动及后代结束时自动回收记录和终帧。流须已创建，错误的流或活动状态会失败。",
    },
    CallSpec {
        name: "stream.edit",
        parameters: &[
            FLOW,
            FRAGMENT,
            EXIT,
            (
                "operation",
                Text,
                "append 填开放边，replace 替换，redirect 改指，insert 插入，disconnect 断开或结束",
            ),
            (
                "target",
                Bytes,
                "append、replace 传已提交片段的 32 字节哈希；redirect 传本流已有成员的哈希。insert 传 32 字节哈希加 4 字节小端续行出口号。disconnect 传 [0] 开放或 [1] 结束。",
            ),
        ],
        returns: &[],
        description: "提交边修改并返回空。改动按序在边界生效，填好等待中的边会唤醒活动。disconnect 的 [1] 也能让停在开放出口的活动正常结束或返回。来源或目标未知、出口号错误、目标与操作不匹配会失败。",
    },
    CallSpec {
        name: "stream.frame.read",
        parameters: &[ACTIVITY],
        returns: &[Bytes],
        description: "读取边界、故障或结束处的帧。返回 192 字节，前 64 字节依次为小端 r8 到 r15，其后是 xmm0 到 xmm7。活动运行中报 Running。",
    },
    CallSpec {
        name: "stream.frame.write",
        parameters: &[
            ACTIVITY,
            (
                "frame",
                Bytes,
                "按 stream.frame.read 布局修改的完整 192 字节帧",
            ),
        ],
        returns: &[],
        description: "在边界或故障处替换寄存器帧，返回空。帧长度不符或活动未暂停时失败。",
    },
    CallSpec {
        name: "stream.region.read",
        parameters: &[ACTIVITY, REGION, OFFSET, ("length", U64, "读取的字节数")],
        returns: &[Bytes],
        description: "从边界或故障活动的区域读取字节，返回字节数组。区域未绑定、范围越界或活动运行中会失败。",
    },
    CallSpec {
        name: "stream.region.write",
        parameters: &[ACTIVITY, REGION, OFFSET, ("data", Bytes, "要写入的字节")],
        returns: &[],
        description: "在边界或故障处改写区域，返回空。区域未绑定、范围越界或活动运行中会失败。",
    },
    CallSpec {
        name: "stream.repair",
        parameters: &[ACTIVITY],
        returns: &[],
        description: "修正帧或区域后重试故障指令，返回空。活动须在可重试故障处。需要换片段时用 stream.repair.at。",
    },
    CallSpec {
        name: "stream.end",
        parameters: &[ACTIVITY],
        returns: &[],
        description: "取消程序流活动并返回空。未知活动或活动正在执行时失败。",
    },
    CallSpec {
        name: "stream.reply",
        parameters: &[
            ACTIVITY,
            ("request", Object, "接口消息事件中的请求 ID"),
            (
                "result",
                U64,
                "单个 u64 返回值。多个值、i64 或空返回列表用 stream.reply.values。",
            ),
        ],
        returns: &[],
        description: "交付 Agent 接口的回复并唤醒调用活动，返回空。调用 Agent、请求 ID 及返回值须匹配待处理调用。",
    },
    CallSpec {
        name: "stream.observe",
        parameters: &[
            FLOW,
            POINT,
            FRAGMENT,
            EXIT,
            ("capture", Text, "register 采整数或 vector 采向量"),
            ("index", U64, "索引 0 至 7，register 对应 r8 至 r15，vector 对应 xmm0 至 xmm7"),
        ],
        returns: &[],
        description: "在边上放一个寄存器观测点，经过时发 stream.observation，返回空。区域采样用 stream.observe.region。无效边、索引或重复 ID 会失败。",
    },
    CallSpec {
        name: "stream.unobserve",
        parameters: &[FLOW, POINT],
        returns: &[],
        description: "移除指定流上的观测点，返回空。未知流或观测点会失败。",
    },
    CallSpec {
        name: "stream.trial.fork",
        parameters: &[ACTIVITY],
        returns: &[Object, Object, Object],
        description: "从活动边界派生试运行，依次返回副本流、写时复制环境和活动。活动未停在边界时失败。",
    },
    CallSpec {
        name: "stream.trial.commit",
        parameters: &[
            TRIAL_FLOW,
            TRIAL_ENV,
            TRIAL_ACTIVITY,
            ("main", Object, "副本来源的主流 ID"),
        ],
        returns: &[],
        description: "把副本上的边修改提交到主流，返回空。区域数据留在副本，对象组合或边版本冲突时失败。",
    },
    CallSpec {
        name: "stream.trial.discard",
        parameters: &[TRIAL_FLOW, TRIAL_ENV, TRIAL_ACTIVITY],
        returns: &[],
        description: "结束并销毁试运行的流、活动执行状态和私有环境，返回空。对象须来自同一次派生。",
    },
];
