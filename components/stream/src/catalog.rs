use iface_environment::{
    CallSpec,
    ValueType::{self, *},
};

type Param = (&'static str, ValueType, &'static str);
const ENV: Param = ("environment", Object, "Environment ID for parsing region and interface name");
const FLOW: Param = ("flow", Object, "Program stream ID being operated on");
const ACTIVITY: Param = ("activity", Object, "activity ID returned by stream.start");
const FRAGMENT: Param = ("fragment", Bytes, "Edge source fragment, 32-byte SHA-256");
const EXIT: Param = ("exit", U64, "Exit numbers in the source fragment are declared in order from 0 starting with .exit");
const POINT: Param = ("observation", Object, "Object ID of the observation point");
const REGION: Param = ("name", Text, "Activity current environment area name");
const OFFSET: Param = ("offset", U64, "Relative byte offset from the region start");
const TRIAL_FLOW: Param = ("trial_flow", Object, "stream.trial.fork returns a copy of the stream");
const TRIAL_ENV: Param = ("trial_environment", Object, "write-time copy environment returned from the same derivation");
const TRIAL_ACTIVITY: Param = ("trial_activity", Object, "The activity returned from the same derivation");

pub const STREAM_CALLS: &[CallSpec] = &[
    CallSpec {
        name: "stream.reply.values",
        parameters: &[
            ACTIVITY,
            ("request", Object, "Pending reply request ID"),
            (
                "values",
                Text,
                "Array of Value JSON objects sorted by signature, for example [{\"U64\":3},{\"I64\":-1}], use [] for no return value",
            ),
        ],
        returns: &[],
        description: "Deliver all return values according to the interface signature and wake up the activity, return empty on success. The call to Agent, request, and each value type must match.",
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
            ("length", U64, "Sample byte count"),
        ],
        returns: &[],
        description: "Sample in the specified exit registration area, placing bytes within the specified range into the observation event when passing through. Invalid exit, area, range, or duplicate ID will fail.",
    },
    CallSpec {
        name: "stream.describe",
        parameters: &[ACTIVITY],
        returns: &[Text],
        description: "Read the current execution summary of the activity and return the text. Provide the same summary and fix parameters as the event for missing code, missing environment, or fragment errors. Fail if the activity is unknown or the carrier is holding a frame.",
    },
    CallSpec {
        name: "stream.repair.at",
        parameters: &[ACTIVITY, ("entry", Bytes, "32-byte hash of the alternative fragment")],
        returns: &[],
        description: "Keep the frame of the failed activity and recover from the newly submitted alternative fragment. Return empty on success, fail if the activity did not fail or the hash is invalid.",
    },
    CallSpec {
        name: "stream.isa",
        parameters: &[],
        returns: &[Text],
        description: "Read instruction set quick reference, return UTF-8 text containing complete fragment examples. This call does not accept parameters.",
    },
    CallSpec {
        name: "stream.submit",
        parameters: &[ENV, ("text", Text, "The complete fragment source code starting from the .entry declaration")],
        returns: &[Bytes],
        description: "Validate and translate the fragment in the specified environment, returning the 32-byte content hash. Missing name declarations are marked as open items. If checksum and translation fail, return the source text hash, line, column, instruction, reason, and fix method.",
    },
    CallSpec {
        name: "stream.create",
        parameters: &[
            (
                "entry",
                Bytes,
                "The 32-byte hash of the submitted entry, or an empty array to create an entry with only open exit 0",
            ),
            ENV,
        ],
        returns: &[Object],
        description: "Create program stream and return stream ID. You can first create an empty entry, and add edges later when code is missing. It will fail if the hash is unknown, length is wrong, or environment is invalid.",
    },
    CallSpec {
        name: "stream.start",
        parameters: &[FLOW, ENV],
        returns: &[Object],
        description: "Start the program stream with Agent identity in the given environment, return the sub-activity ID. The activity and its descendants automatically recycle records and end frames when they end. The stream must have been created, errors in stream or activity status will fail.",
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
                "append fill open edge, replace replace, redirect redirect, insert insert, disconnect disconnect or end",
            ),
            (
                "target",
                Bytes,
                "append, replace pass the 32-byte hash of the submitted fragment; redirect pass the hash of existing members in this stream. insert pass 32-byte hash plus 4-byte little-endian continuation token. disconnect pass [0] open or [1] close.",
            ),
        ],
        returns: &[],
        description: "Submit changes and return empty. Modifications take effect in order at the boundary, filling pending edges will wake up the activity. Disconnecting [1] can also let activities that are stopped at open exits end normally or return. Failure occurs if source or target is unknown, exit number is wrong, or target does not match the operation.",
    },
    CallSpec {
        name: "stream.frame.read",
        parameters: &[ACTIVITY],
        returns: &[Bytes],
        description: "Read frames at boundaries, faults, or ends. Return 192 bytes, the first 64 bytes are little-endian r8 to r15 in sequence, followed by xmm0 to xmm7. Activity is running.",
    },
    CallSpec {
        name: "stream.frame.write",
        parameters: &[
            ACTIVITY,
            (
                "frame",
                Bytes,
                "Full 192-byte frame modified according to stream.frame.read layout",
            ),
        ],
        returns: &[],
        description: "Replace register frame at boundary or fault, return empty. Fail if frame length mismatch or activity not paused.",
    },
    CallSpec {
        name: "stream.region.read",
        parameters: &[ACTIVITY, REGION, OFFSET, ("length", U64, "Number of bytes read")],
        returns: &[Bytes],
        description: "Read bytes from the boundary or faulty activity area, returning a byte array. Failure occurs if the area is unbound, out of range, or the activity is running.",
    },
    CallSpec {
        name: "stream.region.write",
        parameters: &[ACTIVITY, REGION, OFFSET, ("data", Bytes, "Bytes to write")],
        returns: &[],
        description: "Rewrite the region at the boundary or on failure, return empty. Region not bound, out of range, or activity is running will fail.",
    },
    CallSpec {
        name: "stream.repair",
        parameters: &[ACTIVITY],
        returns: &[],
        description: "After repairing the frame or region, retry the failed instruction, return empty. Activity must be at retryable failure point. Use stream.repair.at when needing to replace a fragment.",
    },
    CallSpec {
        name: "stream.end",
        parameters: &[ACTIVITY],
        returns: &[],
        description: "Cancel program stream activity and return empty. Fail if unknown activity or activity is in execution.",
    },
    CallSpec {
        name: "stream.reply",
        parameters: &[
            ACTIVITY,
            ("request", Object, "Request ID in interface message event"),
            (
                "result",
                U64,
                "Single u64 return value. Multiple values, i64, or empty return list use stream.reply.values.",
            ),
        ],
        returns: &[],
        description: "Deliver the Agent interface response to reply and wake up the calling activity, return empty. The called Agent, request ID, and return value must match the pending call.",
    },
    CallSpec {
        name: "stream.observe",
        parameters: &[
            FLOW,
            POINT,
            FRAGMENT,
            EXIT,
            ("capture", Text, "register worker or vector worker"),
            ("index", U64, "Index 0 to 7, register corresponds to r8 to r15, vector corresponds to xmm0 to xmm7"),
        ],
        returns: &[],
        description: "Place a register observation point on the edge, which emits stream.observation when passed, returning empty. Regional sampling uses stream.observe.region. Invalid edges, indices, or duplicate IDs will fail.",
    },
    CallSpec {
        name: "stream.unobserve",
        parameters: &[FLOW, POINT],
        returns: &[],
        description: "Remove the breakpoint on the specified stream, return empty. Unknown stream or breakpoint will fail.",
    },
    CallSpec {
        name: "stream.trial.fork",
        parameters: &[ACTIVITY],
        returns: &[Object, Object, Object],
        description: "Derive a trial run from the activity boundary, returning sequentially the copy stream, copy-on-write environment, and activity. Fail if the activity does not stop at the boundary.",
    },
    CallSpec {
        name: "stream.trial.commit",
        parameters: &[
            TRIAL_FLOW,
            TRIAL_ENV,
            TRIAL_ACTIVITY,
            ("main", Object, "Mainstream ID of the copy source"),
        ],
        returns: &[],
        description: "Submit the modified edges from the replica to the main stream, return empty. The area data remains on the replica, and it fails when object composition or edge version conflicts.",
    },
    CallSpec {
        name: "stream.trial.discard",
        parameters: &[TRIAL_FLOW, TRIAL_ENV, TRIAL_ACTIVITY],
        returns: &[],
        description: "End and destroy the trial run stream, activity execution state, and private environment, return empty. The object must come from the same derivation.",
    },
];
