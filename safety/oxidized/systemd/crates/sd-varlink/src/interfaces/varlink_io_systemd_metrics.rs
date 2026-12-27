use crate::idl::*;

pub const TYPE_METRIC_FAMILY_TYPE: Symbol = enum_type(
    "MetricFamilyType",
    &[
        comment("A counter metric family type which is a monotonically increasing value"),
        enum_value("counter"),
        comment("A gauge metric family type which is a value that can go up and down"),
        enum_value("gauge"),
        comment("A string metric family type"),
        enum_value("string"),
        comment("An object metric family type whose value is an arbitrary JSON object"),
        enum_value("object"),
    ],
);

pub const ERROR_NO_SUCH_METRIC: Symbol = error("NoSuchMetric", &[]);

pub const METHOD_LIST: Symbol = method_full(
    "List",
    REQUIRES_MORE,
    &[
        comment(
            "Metric family name, e.g. io.systemd.Manager.unitsByTypeTotal or io.systemd.Manager.unitActiveState",
        ),
        output("name", STRING, 0),
        comment("Metric object name can be unit name, process name, etc, e.g. dev-hvc0.device"),
        output("object", STRING, NULLABLE),
        comment(
            "Metric fields are values to differentiate between different metrics in the same metric family",
        ),
        output("fields", OBJECT, NULLABLE),
        comment("Metric value"),
        output("value", ANY, 0),
    ],
);

pub const METHOD_DESCRIBE: Symbol = method_full(
    "Describe",
    REQUIRES_MORE,
    &[
        comment("Metric family name"),
        output("name", STRING, 0),
        comment("Metric family description"),
        output("description", STRING, 0),
        comment("Metric family type"),
        output_by_type("type", "MetricFamilyType", 0),
    ],
);

pub static VL_INTERFACE_IO_SYSTEMD_METRICS: Interface = interface(
    "io.systemd.Metrics",
    &[
        interface_comment("Metrics APIs"),
        symbol_comment("An enum representing various metric family types"),
        TYPE_METRIC_FAMILY_TYPE,
        symbol_comment(
            "Method to get a list of metrics among which the collection of related metrics forms a metric family",
        ),
        METHOD_LIST,
        symbol_comment("Method to get the metric families"),
        METHOD_DESCRIBE,
        symbol_comment("No such metric found"),
        ERROR_NO_SUCH_METRIC,
    ],
);
