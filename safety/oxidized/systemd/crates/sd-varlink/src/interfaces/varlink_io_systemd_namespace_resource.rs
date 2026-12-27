use crate::idl::*;

pub const TYPE_ALLOCATE_USER_RANGE_TYPE: Symbol = enum_type(
    "AllocateUserRangeType",
    &[
        comment(
            "Allocate a transient UID/GID range from the dynamic range pool. This is the default.",
        ),
        enum_value("managed"),
        comment(
            "Create a user namespace that maps the peer UID/GID to itself instead of allocating a transient UID range.",
        ),
        enum_value("self"),
    ],
);

pub const METHOD_ALLOCATE_USER_RANGE: Symbol = method(
    "AllocateUserRange",
    &[
        comment(
            "The name for the user namespace, a short string that must be fit to be included in a file name and in a user name. This name is included in the user records announced via NSS and is otherwise useful for debugging.",
        ),
        input("name", STRING, 0),
        comment(
            "Controls whether to mangle the provided name if needed so that it is suitable for naming a user namespace. If true this will shorten the name as necessary or randomize it if that's not sufficient. If null defaults to false.",
        ),
        input("mangleName", BOOL, NULLABLE),
        comment("The number of UIDs to assign. Must be 1 or 65536. If type is 'self', must be 1."),
        input("size", INT, 0),
        comment(
            "The target UID inside the user namespace. If not specified defaults to 0. If type is 'self', must be 0 or unset in which case the peer UID is mapped to itself.",
        ),
        input("target", INT, NULLABLE),
        comment("A file descriptor to an allocated userns with no current UID range assignments"),
        input("userNamespaceFileDescriptor", INT, 0),
        comment(
            "The type of allocation to perform. If 'managed' (the default), a transient UID/GID range is allocated from the dynamic range pool. If 'self', the peer UID/GID is mapped to itself. Defaults to 'managed'.",
        ),
        input_by_type("type", "AllocateUserRangeType", NULLABLE),
        comment(
            "Number of transient 64K container UID/GID ranges to delegate. These are mapped 1:1 into the user namespace and can be used by nested user namespaces for container workloads. Must be between 0 and 16. Defaults to 0.",
        ),
        input("delegateContainerRanges", INT, NULLABLE),
        comment("If true, map the foreign UID range 1:1 into the user namespace."),
        input("mapForeign", BOOL, NULLABLE),
        comment(
            "The name assigned to the user namespace. (This is particularly interesting in case mangleName was enabled).",
        ),
        output("name", STRING, NULLABLE),
    ],
);

pub const METHOD_REGISTER_USER_NAMESPACE: Symbol = method(
    "RegisterUserNamespace",
    &[
        comment(
            "The name for the user namespace, a short string that must be fit to be included in a file name and in a user name, as in AllocateUserRange().",
        ),
        input("name", STRING, 0),
        comment(
            "Controls whether to mangle the provided name if needed so that it is suitable for naming a user namespace, as in AllocateUserRange()",
        ),
        input("mangleName", BOOL, NULLABLE),
        comment("A user namespace file descriptor that is fully initialized"),
        input("userNamespaceFileDescriptor", INT, 0),
        comment("The name assigned to the user namespace"),
        output("name", STRING, NULLABLE),
    ],
);

pub const METHOD_ADD_MOUNT_TO_USER_NAMESPACE: Symbol = method(
    "AddMountToUserNamespace",
    &[
        comment(
            "A user namespace file descriptor previously allocated via AllocateUserRange() or registered via RegisterUserNamespace().",
        ),
        input("userNamespaceFileDescriptor", INT, 0),
        comment(
            "A mount file descriptor for the mount to allowlist for the specified user namespace.",
        ),
        input("mountFileDescriptor", INT, 0),
    ],
);

pub const METHOD_ADD_CONTROL_GROUP_TO_USER_NAMESPACE: Symbol = method(
    "AddControlGroupToUserNamespace",
    &[
        comment(
            "A user namespace file descriptor previously allocated via AllocateUserRange() or registered via RegisterUserNamespace().",
        ),
        input("userNamespaceFileDescriptor", INT, 0),
        comment(
            "A file descriptor referencing a cgroup to assign to the root user of the specified user namespace.",
        ),
        input("controlGroupFileDescriptor", INT, 0),
    ],
);

pub const METHOD_ADD_NETWORK_TO_USER_NAMESPACE: Symbol = method(
    "AddNetworkToUserNamespace",
    &[
        comment(
            "A user namespace file descriptor previously allocated via AllocateUserRange() or registered via RegisterUserNamespace().",
        ),
        input("userNamespaceFileDescriptor", INT, 0),
        comment(
            "A network namespace file descriptor to assign the network interface to. Only applies to network interfaces of type 'veth'.",
        ),
        input("networkNamespaceFileDescriptor", INT, NULLABLE),
        comment(
            "The network interface name to use for the network interface inside the network namespace. Only applies to network interfaces of type 'veth'.",
        ),
        input("namespaceInterfaceName", STRING, NULLABLE),
        comment(
            "The networking mode, one of 'veth' or 'tap'. If the former is selected a virtual Ethernet link between host and namespace is created. If the latter is selected an Ethernet Tap link is created and a file descriptor is returned for the namespace side.",
        ),
        input("mode", STRING, 0),
        comment("The chosen network interface name for the host side of the network."),
        output("hostInterfaceName", STRING, 0),
        comment(
            "The chosen network interface name for the namespace side of the network. Only applies to network interfaces of type 'veth'.",
        ),
        output("namespaceInterfaceName", STRING, NULLABLE),
        comment(
            "The file descriptor for the namespace side of the network. Only applies to network interfaces of type 'tap'.",
        ),
        output("interfaceFileDescriptor", INT, NULLABLE),
    ],
);

pub const ERROR_USER_NAMESPACE_INTERFACE_NOT_SUPPORTED: Symbol =
    error("UserNamespaceInterfaceNotSupported", &[]);

pub const ERROR_NAME_EXISTS: Symbol = error("NameExists", &[]);

pub const ERROR_USER_NAMESPACE_EXISTS: Symbol = error("UserNamespaceExists", &[]);

pub const ERROR_DYNAMIC_RANGE_UNAVAILABLE: Symbol = error("DynamicRangeUnavailable", &[]);

pub const ERROR_NO_DYNAMIC_RANGE: Symbol = error("NoDynamicRange", &[]);

pub const ERROR_USER_NAMESPACE_NOT_REGISTERED: Symbol = error("UserNamespaceNotRegistered", &[]);

pub const ERROR_USER_NAMESPACE_WITHOUT_USER_RANGE: Symbol =
    error("UserNamespaceWithoutUserRange", &[]);

pub const ERROR_TOO_MANY_CONTROL_GROUPS: Symbol = error("TooManyControlGroups", &[]);

pub const ERROR_CONTROL_GROUP_ALREADY_ADDED: Symbol = error("ControlGroupAlreadyAdded", &[]);

pub const ERROR_TOO_MANY_NETWORK_INTERFACES: Symbol = error("TooManyNetworkInterfaces", &[]);

pub const ERROR_TOO_MANY_DELEGATIONS: Symbol = error("TooManyDelegations", &[]);

pub static VL_INTERFACE_IO_SYSTEMD_NAMESPACE_RESOURCE: Interface = interface(
    "io.systemd.NamespaceResource",
    &[
        interface_comment(
            "Allocate transient UID ranges for user namespace, and assign mounts, cgroups and networking devices to them",
        ),
        symbol_comment("The type of user range allocation to perform."),
        TYPE_ALLOCATE_USER_RANGE_TYPE,
        symbol_comment(
            "Assigns a UID range to a client-allocated user namespace that has no UID range assigned so far, and registers it for assignment of other resources.",
        ),
        METHOD_ALLOCATE_USER_RANGE,
        symbol_comment(
            "Registers an already initialized user namespace for assignment of resources.",
        ),
        METHOD_REGISTER_USER_NAMESPACE,
        symbol_comment(
            "Adds a mount to a user namespace previously allocated or registered via AllocateUserRange() or RegisterUserNamespace(). This allowlists the mount for access by the user namespace.",
        ),
        METHOD_ADD_MOUNT_TO_USER_NAMESPACE,
        symbol_comment(
            "Adds a cgroup to a user namespace previously allocated or registered via AllocateUserRange() or RegisterUserNamespace(). This passes ownership of the referenced cgroup to the user namespace's root user, and ensures the cgroup gets deleted when the user namespace is released.",
        ),
        METHOD_ADD_CONTROL_GROUP_TO_USER_NAMESPACE,
        symbol_comment(
            "Adds a network interface to a user namespace previously allocated or registered via AllocateUserRange() or RegisterUserNamespace(). This creates a 'veth' or 'tap' device that is assigned to the user namespace, or owned by its root user.",
        ),
        METHOD_ADD_NETWORK_TO_USER_NAMESPACE,
        symbol_comment(
            "User namespace delegation via io.systemd.NamespaceResource is not supported.",
        ),
        ERROR_USER_NAMESPACE_INTERFACE_NOT_SUPPORTED,
        symbol_comment("A user namespace under the specified name exists already."),
        ERROR_NAME_EXISTS,
        symbol_comment("The specified user namespace has been registered before."),
        ERROR_USER_NAMESPACE_EXISTS,
        symbol_comment("The dynamic UID range is exhausted already."),
        ERROR_DYNAMIC_RANGE_UNAVAILABLE,
        symbol_comment("The dynamic UID range is not available on this system."),
        ERROR_NO_DYNAMIC_RANGE,
        symbol_comment("The specified user namespace has not been registered."),
        ERROR_USER_NAMESPACE_NOT_REGISTERED,
        symbol_comment("The specified user namespace has no UID range assigned."),
        ERROR_USER_NAMESPACE_WITHOUT_USER_RANGE,
        symbol_comment("The per-user namespace limit of cgroups has been reached."),
        ERROR_TOO_MANY_CONTROL_GROUPS,
        symbol_comment("The specified cgroup has already been added to the user namespace."),
        ERROR_CONTROL_GROUP_ALREADY_ADDED,
        symbol_comment("The per-user namespace limit of network interfaces has been reached."),
        ERROR_TOO_MANY_NETWORK_INTERFACES,
        symbol_comment("The specified number of delegations exceeds the maximum allowed."),
        ERROR_TOO_MANY_DELEGATIONS,
    ],
);
