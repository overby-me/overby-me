use crate::idl::*;

pub const TYPE_JOB_TYPE: Symbol = enum_type(
    "JobType",
    &[
        enum_value("start"),
        enum_value("verify_active"),
        enum_value("stop"),
        enum_value("reload"),
        enum_value("reload_or_start"),
        enum_value("restart"),
        enum_value("try_restart"),
        enum_value("try_reload"),
        enum_value("nop"),
    ],
);

pub const TYPE_JOB_STATE: Symbol = enum_type(
    "JobState",
    &[
        enum_value("waiting"),
        enum_value("running"),
        enum_value("finished"),
    ],
);

pub const TYPE_JOB_RESULT: Symbol = enum_type(
    "JobResult",
    &[
        enum_value("done"),
        enum_value("canceled"),
        enum_value("timeout"),
        enum_value("failed"),
        enum_value("dependency"),
        enum_value("skipped"),
        enum_value("invalid"),
        enum_value("assert"),
        enum_value("unsupported"),
        enum_value("collected"),
        enum_value("once"),
        enum_value("frozen"),
        enum_value("concurrency"),
    ],
);

pub const TYPE_JOB: Symbol = struct_type(
    "Job",
    &[
        comment("The numeric job ID"),
        field("Id", INT, 0),
        comment("The unit name this job operates on"),
        field("Unit", STRING, NULLABLE),
        comment("The job type"),
        field_by_type("JobType", "JobType", 0),
        comment(
            "Current job state. 'finished' indicates the job has completed; in that case Result is also set.",
        ),
        field_by_type("State", "JobState", NULLABLE),
        comment("Job result. Only set once the job has reached the 'finished' state."),
        field_by_type("Result", "JobResult", NULLABLE),
        comment("Activation details describing what triggered this job, as key-value pairs"),
        field("ActivationDetails", STRING, NULLABLE | MAP),
    ],
);

pub const ERROR_NO_SUCH_JOB: Symbol = error("NoSuchJob", &[field("parameter", STRING, NULLABLE)]);

pub const METHOD_LIST: Symbol = method_full(
    "List",
    SUPPORTS_MORE,
    &[
        comment("If non-null, filter by job ID"),
        input("id", INT, NULLABLE),
        comment("If non-null, filter by unit name"),
        input("unit", STRING, NULLABLE),
        comment("The numeric job ID"),
        output("Id", INT, 0),
        comment("The unit name this job operates on"),
        output("Unit", STRING, NULLABLE),
        comment("The job type"),
        output_by_type("JobType", "JobType", 0),
        comment(
            "Current job state. 'finished' indicates the job has completed; in that case Result is also set.",
        ),
        output_by_type("State", "JobState", NULLABLE),
        comment("Job result. Only set once the job has reached the 'finished' state."),
        output_by_type("Result", "JobResult", NULLABLE),
        comment("Activation details describing what triggered this job, as key-value pairs"),
        output("ActivationDetails", STRING, NULLABLE | MAP),
    ],
);

pub const METHOD_CANCEL: Symbol = method(
    "Cancel",
    &[comment("The job ID to cancel"), input("id", INT, 0)],
);

pub const METHOD_CLEAR_ALL: Symbol = method("ClearAll", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_JOB: Interface = interface(
    "io.systemd.Job",
    &[
        interface_comment("Job management interface for the systemd service manager."),
        symbol_comment("List queued jobs"),
        METHOD_LIST,
        symbol_comment("Cancel a specific job"),
        METHOD_CANCEL,
        symbol_comment("Cancel all pending jobs"),
        METHOD_CLEAR_ALL,
        symbol_comment("Job type"),
        TYPE_JOB_TYPE,
        symbol_comment("Job state"),
        TYPE_JOB_STATE,
        symbol_comment("Job result"),
        TYPE_JOB_RESULT,
        symbol_comment("A job object"),
        TYPE_JOB,
        symbol_comment("The specified job does not exist"),
        ERROR_NO_SUCH_JOB,
    ],
);
