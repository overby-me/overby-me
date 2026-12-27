//! Every error name of upstream's sd-bus-protocol.h and bus-common-errors.h, under its C name.

pub const SD_BUS_ERROR_FAILED: &str = "org.freedesktop.DBus.Error.Failed";
pub const SD_BUS_ERROR_NO_MEMORY: &str = "org.freedesktop.DBus.Error.NoMemory";
pub const SD_BUS_ERROR_SERVICE_UNKNOWN: &str = "org.freedesktop.DBus.Error.ServiceUnknown";
pub const SD_BUS_ERROR_NAME_HAS_NO_OWNER: &str = "org.freedesktop.DBus.Error.NameHasNoOwner";
pub const SD_BUS_ERROR_NO_REPLY: &str = "org.freedesktop.DBus.Error.NoReply";
pub const SD_BUS_ERROR_IO_ERROR: &str = "org.freedesktop.DBus.Error.IOError";
pub const SD_BUS_ERROR_BAD_ADDRESS: &str = "org.freedesktop.DBus.Error.BadAddress";
pub const SD_BUS_ERROR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";
pub const SD_BUS_ERROR_LIMITS_EXCEEDED: &str = "org.freedesktop.DBus.Error.LimitsExceeded";
pub const SD_BUS_ERROR_ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
pub const SD_BUS_ERROR_AUTH_FAILED: &str = "org.freedesktop.DBus.Error.AuthFailed";
pub const SD_BUS_ERROR_NO_SERVER: &str = "org.freedesktop.DBus.Error.NoServer";
pub const SD_BUS_ERROR_TIMEOUT: &str = "org.freedesktop.DBus.Error.Timeout";
pub const SD_BUS_ERROR_NO_NETWORK: &str = "org.freedesktop.DBus.Error.NoNetwork";
pub const SD_BUS_ERROR_ADDRESS_IN_USE: &str = "org.freedesktop.DBus.Error.AddressInUse";
pub const SD_BUS_ERROR_DISCONNECTED: &str = "org.freedesktop.DBus.Error.Disconnected";
pub const SD_BUS_ERROR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
pub const SD_BUS_ERROR_FILE_NOT_FOUND: &str = "org.freedesktop.DBus.Error.FileNotFound";
pub const SD_BUS_ERROR_FILE_EXISTS: &str = "org.freedesktop.DBus.Error.FileExists";
pub const SD_BUS_ERROR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
pub const SD_BUS_ERROR_UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";
pub const SD_BUS_ERROR_UNKNOWN_INTERFACE: &str = "org.freedesktop.DBus.Error.UnknownInterface";
pub const SD_BUS_ERROR_UNKNOWN_PROPERTY: &str = "org.freedesktop.DBus.Error.UnknownProperty";
pub const SD_BUS_ERROR_PROPERTY_READ_ONLY: &str = "org.freedesktop.DBus.Error.PropertyReadOnly";
pub const SD_BUS_ERROR_UNIX_PROCESS_ID_UNKNOWN: &str =
    "org.freedesktop.DBus.Error.UnixProcessIdUnknown";
pub const SD_BUS_ERROR_INVALID_SIGNATURE: &str = "org.freedesktop.DBus.Error.InvalidSignature";
pub const SD_BUS_ERROR_INCONSISTENT_MESSAGE: &str =
    "org.freedesktop.DBus.Error.InconsistentMessage";
pub const SD_BUS_ERROR_TIMED_OUT: &str = "org.freedesktop.DBus.Error.TimedOut";
pub const SD_BUS_ERROR_MATCH_RULE_NOT_FOUND: &str = "org.freedesktop.DBus.Error.MatchRuleNotFound";
pub const SD_BUS_ERROR_MATCH_RULE_INVALID: &str = "org.freedesktop.DBus.Error.MatchRuleInvalid";
pub const SD_BUS_ERROR_INTERACTIVE_AUTHORIZATION_REQUIRED: &str =
    "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired";
pub const SD_BUS_ERROR_INVALID_FILE_CONTENT: &str = "org.freedesktop.DBus.Error.InvalidFileContent";
pub const SD_BUS_ERROR_SELINUX_SECURITY_CONTEXT_UNKNOWN: &str =
    "org.freedesktop.DBus.Error.SELinuxSecurityContextUnknown";
pub const SD_BUS_ERROR_OBJECT_PATH_IN_USE: &str = "org.freedesktop.DBus.Error.ObjectPathInUse";

pub const BUS_ERROR_NO_SUCH_UNIT: &str = "org.freedesktop.systemd1.NoSuchUnit";
pub const BUS_ERROR_NO_SUCH_PROCESS: &str = "org.freedesktop.systemd1.NoSuchProcess";
pub const BUS_ERROR_NO_UNIT_FOR_PID: &str = "org.freedesktop.systemd1.NoUnitForPID";
pub const BUS_ERROR_NO_UNIT_FOR_INVOCATION_ID: &str =
    "org.freedesktop.systemd1.NoUnitForInvocationID";
pub const BUS_ERROR_UNIT_EXISTS: &str = "org.freedesktop.systemd1.UnitExists";
pub const BUS_ERROR_LOAD_FAILED: &str = "org.freedesktop.systemd1.LoadFailed";
pub const BUS_ERROR_BAD_UNIT_SETTING: &str = "org.freedesktop.systemd1.BadUnitSetting";
pub const BUS_ERROR_JOB_FAILED: &str = "org.freedesktop.systemd1.JobFailed";
pub const BUS_ERROR_NO_SUCH_JOB: &str = "org.freedesktop.systemd1.NoSuchJob";
pub const BUS_ERROR_NOT_SUBSCRIBED: &str = "org.freedesktop.systemd1.NotSubscribed";
pub const BUS_ERROR_ALREADY_SUBSCRIBED: &str = "org.freedesktop.systemd1.AlreadySubscribed";
pub const BUS_ERROR_ONLY_BY_DEPENDENCY: &str = "org.freedesktop.systemd1.OnlyByDependency";
pub const BUS_ERROR_TRANSACTION_JOBS_CONFLICTING: &str =
    "org.freedesktop.systemd1.TransactionJobsConflicting";
pub const BUS_ERROR_TRANSACTION_ORDER_IS_CYCLIC: &str =
    "org.freedesktop.systemd1.TransactionOrderIsCyclic";
pub const BUS_ERROR_TRANSACTION_IS_DESTRUCTIVE: &str =
    "org.freedesktop.systemd1.TransactionIsDestructive";
pub const BUS_ERROR_UNIT_MASKED: &str = "org.freedesktop.systemd1.UnitMasked";
pub const BUS_ERROR_UNIT_GENERATED: &str = "org.freedesktop.systemd1.UnitGenerated";
pub const BUS_ERROR_UNIT_LINKED: &str = "org.freedesktop.systemd1.UnitLinked";
pub const BUS_ERROR_UNIT_BAD_PATH: &str = "org.freedesktop.systemd1.UnitBadPath";
pub const BUS_ERROR_JOB_TYPE_NOT_APPLICABLE: &str = "org.freedesktop.systemd1.JobTypeNotApplicable";
pub const BUS_ERROR_CONCURRENCY_LIMIT_REACHED: &str =
    "org.freedesktop.systemd1.ConcurrencyLimitReached";
pub const BUS_ERROR_NO_ISOLATION: &str = "org.freedesktop.systemd1.NoIsolation";
pub const BUS_ERROR_SHUTTING_DOWN: &str = "org.freedesktop.systemd1.ShuttingDown";
pub const BUS_ERROR_SCOPE_NOT_RUNNING: &str = "org.freedesktop.systemd1.ScopeNotRunning";
pub const BUS_ERROR_NO_SUCH_DYNAMIC_USER: &str = "org.freedesktop.systemd1.NoSuchDynamicUser";
pub const BUS_ERROR_NOT_REFERENCED: &str = "org.freedesktop.systemd1.NotReferenced";
pub const BUS_ERROR_NOTHING_TO_CLEAN: &str = "org.freedesktop.systemd1.NothingToClean";
pub const BUS_ERROR_UNIT_BUSY: &str = "org.freedesktop.systemd1.UnitBusy";
pub const BUS_ERROR_UNIT_INACTIVE: &str = "org.freedesktop.systemd1.UnitInactive";
pub const BUS_ERROR_FREEZE_CANCELLED: &str = "org.freedesktop.systemd1.FreezeCancelled";
pub const BUS_ERROR_FILE_DESCRIPTOR_STORE_DISABLED: &str =
    "org.freedesktop.systemd1.FileDescriptorStoreDisabled";
pub const BUS_ERROR_FROZEN_BY_PARENT: &str = "org.freedesktop.systemd1.FrozenByParent";
pub const BUS_ERROR_NO_SUCH_MACHINE: &str = "org.freedesktop.machine1.NoSuchMachine";
pub const BUS_ERROR_NO_SUCH_IMAGE: &str = "org.freedesktop.machine1.NoSuchImage";
pub const BUS_ERROR_NO_MACHINE_FOR_PID: &str = "org.freedesktop.machine1.NoMachineForPID";
pub const BUS_ERROR_MACHINE_EXISTS: &str = "org.freedesktop.machine1.MachineExists";
pub const BUS_ERROR_NO_PRIVATE_NETWORKING: &str = "org.freedesktop.machine1.NoPrivateNetworking";
pub const BUS_ERROR_NO_SUCH_USER_MAPPING: &str = "org.freedesktop.machine1.NoSuchUserMapping";
pub const BUS_ERROR_NO_SUCH_GROUP_MAPPING: &str = "org.freedesktop.machine1.NoSuchGroupMapping";
pub const BUS_ERROR_NO_SUCH_PORTABLE_IMAGE: &str = "org.freedesktop.portable1.NoSuchImage";
pub const BUS_ERROR_BAD_PORTABLE_IMAGE_TYPE: &str = "org.freedesktop.portable1.BadImageType";
pub const BUS_ERROR_NO_MATCHING_UNIT_FILES: &str = "org.freedesktop.portable1.NoMatchingUnitFiles";
pub const BUS_ERROR_NO_SUCH_SESSION: &str = "org.freedesktop.login1.NoSuchSession";
pub const BUS_ERROR_NO_SESSION_FOR_PID: &str = "org.freedesktop.login1.NoSessionForPID";
pub const BUS_ERROR_NO_SUCH_USER: &str = "org.freedesktop.login1.NoSuchUser";
pub const BUS_ERROR_NO_USER_FOR_PID: &str = "org.freedesktop.login1.NoUserForPID";
pub const BUS_ERROR_NO_SUCH_SEAT: &str = "org.freedesktop.login1.NoSuchSeat";
pub const BUS_ERROR_SESSION_NOT_ON_SEAT: &str = "org.freedesktop.login1.SessionNotOnSeat";
pub const BUS_ERROR_NOT_IN_CONTROL: &str = "org.freedesktop.login1.NotInControl";
pub const BUS_ERROR_DEVICE_IS_TAKEN: &str = "org.freedesktop.login1.DeviceIsTaken";
pub const BUS_ERROR_DEVICE_NOT_TAKEN: &str = "org.freedesktop.login1.DeviceNotTaken";
pub const BUS_ERROR_OPERATION_IN_PROGRESS: &str = "org.freedesktop.login1.OperationInProgress";
pub const BUS_ERROR_SLEEP_VERB_NOT_SUPPORTED: &str = "org.freedesktop.login1.SleepVerbNotSupported";
pub const BUS_ERROR_SESSION_BUSY: &str = "org.freedesktop.login1.SessionBusy";
pub const BUS_ERROR_NOT_YOUR_DEVICE: &str = "org.freedesktop.login1.NotYourDevice";
pub const BUS_ERROR_DESIGNATED_MAINTENANCE_TIME_NOT_SCHEDULED: &str =
    "org.freedesktop.login1.DesignatedMaintenanceTimeNotScheduled";
pub const BUS_ERROR_BLOCKED_BY_INHIBITOR_LOCK: &str =
    "org.freedesktop.login1.BlockedByInhibitorLock";
pub const BUS_ERROR_AUTOMATIC_TIME_SYNC_ENABLED: &str =
    "org.freedesktop.timedate1.AutomaticTimeSyncEnabled";
pub const BUS_ERROR_NO_NTP_SUPPORT: &str = "org.freedesktop.timedate1.NoNTPSupport";
pub const BUS_ERROR_NO_NAME_SERVERS: &str = "org.freedesktop.resolve1.NoNameServers";
pub const BUS_ERROR_INVALID_REPLY: &str = "org.freedesktop.resolve1.InvalidReply";
pub const BUS_ERROR_NO_SUCH_RR: &str = "org.freedesktop.resolve1.NoSuchRR";
pub const BUS_ERROR_CNAME_LOOP: &str = "org.freedesktop.resolve1.CNameLoop";
pub const BUS_ERROR_ABORTED: &str = "org.freedesktop.resolve1.Aborted";
pub const BUS_ERROR_NO_SUCH_SERVICE: &str = "org.freedesktop.resolve1.NoSuchService";
pub const BUS_ERROR_INCONSISTENT_SERVICE_RECORDS: &str =
    "org.freedesktop.resolve1.InconsistentServiceRecords";
pub const BUS_ERROR_DNSSEC_FAILED: &str = "org.freedesktop.resolve1.DnssecFailed";
pub const BUS_ERROR_NO_TRUST_ANCHOR: &str = "org.freedesktop.resolve1.NoTrustAnchor";
pub const BUS_ERROR_RR_TYPE_UNSUPPORTED: &str =
    "org.freedesktop.resolve1.ResourceRecordTypeUnsupported";
pub const BUS_ERROR_NO_SUCH_LINK: &str = "org.freedesktop.resolve1.NoSuchLink";
pub const BUS_ERROR_LINK_BUSY: &str = "org.freedesktop.resolve1.LinkBusy";
pub const BUS_ERROR_NETWORK_DOWN: &str = "org.freedesktop.resolve1.NetworkDown";
pub const BUS_ERROR_NO_SOURCE: &str = "org.freedesktop.resolve1.NoSource";
pub const BUS_ERROR_STUB_LOOP: &str = "org.freedesktop.resolve1.StubLoop";
pub const BUS_ERROR_NO_SUCH_DNSSD_SERVICE: &str = "org.freedesktop.resolve1.NoSuchDnssdService";
pub const BUS_ERROR_DNSSD_SERVICE_EXISTS: &str = "org.freedesktop.resolve1.DnssdServiceExists";
pub const BUS_ERROR_NO_SUCH_DELEGATE: &str = "org.freedesktop.resolve1.NoSuchDelegate";
pub const BUS_ERROR_DNS_FORMERR: &str = "org.freedesktop.resolve1.DnsError.FORMERR";
pub const BUS_ERROR_DNS_SERVFAIL: &str = "org.freedesktop.resolve1.DnsError.SERVFAIL";
pub const BUS_ERROR_DNS_NXDOMAIN: &str = "org.freedesktop.resolve1.DnsError.NXDOMAIN";
pub const BUS_ERROR_DNS_NOTIMP: &str = "org.freedesktop.resolve1.DnsError.NOTIMP";
pub const BUS_ERROR_DNS_REFUSED: &str = "org.freedesktop.resolve1.DnsError.REFUSED";
pub const BUS_ERROR_DNS_YXDOMAIN: &str = "org.freedesktop.resolve1.DnsError.YXDOMAIN";
pub const BUS_ERROR_DNS_YRRSET: &str = "org.freedesktop.resolve1.DnsError.YRRSET";
pub const BUS_ERROR_DNS_NXRRSET: &str = "org.freedesktop.resolve1.DnsError.NXRRSET";
pub const BUS_ERROR_DNS_NOTAUTH: &str = "org.freedesktop.resolve1.DnsError.NOTAUTH";
pub const BUS_ERROR_DNS_NOTZONE: &str = "org.freedesktop.resolve1.DnsError.NOTZONE";
pub const BUS_ERROR_DNS_BADVERS: &str = "org.freedesktop.resolve1.DnsError.BADVERS";
pub const BUS_ERROR_DNS_BADKEY: &str = "org.freedesktop.resolve1.DnsError.BADKEY";
pub const BUS_ERROR_DNS_BADTIME: &str = "org.freedesktop.resolve1.DnsError.BADTIME";
pub const BUS_ERROR_DNS_BADMODE: &str = "org.freedesktop.resolve1.DnsError.BADMODE";
pub const BUS_ERROR_DNS_BADNAME: &str = "org.freedesktop.resolve1.DnsError.BADNAME";
pub const BUS_ERROR_DNS_BADALG: &str = "org.freedesktop.resolve1.DnsError.BADALG";
pub const BUS_ERROR_DNS_BADTRUNC: &str = "org.freedesktop.resolve1.DnsError.BADTRUNC";
pub const BUS_ERROR_DNS_BADCOOKIE: &str = "org.freedesktop.resolve1.DnsError.BADCOOKIE";
pub const BUS_ERROR_NO_SUCH_TRANSFER: &str = "org.freedesktop.import1.NoSuchTransfer";
pub const BUS_ERROR_TRANSFER_IN_PROGRESS: &str = "org.freedesktop.import1.TransferInProgress";
pub const BUS_ERROR_NO_PRODUCT_UUID: &str = "org.freedesktop.hostname1.NoProductUUID";
pub const BUS_ERROR_NO_HARDWARE_SERIAL: &str = "org.freedesktop.hostname1.NoHardwareSerial";
pub const BUS_ERROR_FIELD_NOT_SET: &str = "org.freedesktop.hostname1.FieldNotSet";
pub const BUS_ERROR_FILE_IS_PROTECTED: &str = "org.freedesktop.hostname1.FileIsProtected";
pub const BUS_ERROR_READ_ONLY_FILESYSTEM: &str = "org.freedesktop.hostname1.ReadOnlyFilesystem";
pub const BUS_ERROR_SPEED_METER_INACTIVE: &str = "org.freedesktop.network1.SpeedMeterInactive";
pub const BUS_ERROR_UNMANAGED_INTERFACE: &str = "org.freedesktop.network1.UnmanagedInterface";
pub const BUS_ERROR_NETWORK_ALREADY_RELOADING: &str = "org.freedesktop.network1.AlreadyReloading";
pub const BUS_ERROR_NO_SUCH_HOME: &str = "org.freedesktop.home1.NoSuchHome";
pub const BUS_ERROR_UID_IN_USE: &str = "org.freedesktop.home1.UIDInUse";
pub const BUS_ERROR_USER_NAME_EXISTS: &str = "org.freedesktop.home1.UserNameExists";
pub const BUS_ERROR_HOME_EXISTS: &str = "org.freedesktop.home1.HomeExists";
pub const BUS_ERROR_HOME_ALREADY_ACTIVE: &str = "org.freedesktop.home1.HomeAlreadyActive";
pub const BUS_ERROR_HOME_ALREADY_FIXATED: &str = "org.freedesktop.home1.HomeAlreadyFixated";
pub const BUS_ERROR_HOME_UNFIXATED: &str = "org.freedesktop.home1.HomeUnfixated";
pub const BUS_ERROR_HOME_NOT_ACTIVE: &str = "org.freedesktop.home1.HomeNotActive";
pub const BUS_ERROR_HOME_ABSENT: &str = "org.freedesktop.home1.HomeAbsent";
pub const BUS_ERROR_HOME_BUSY: &str = "org.freedesktop.home1.HomeBusy";
pub const BUS_ERROR_BAD_PASSWORD: &str = "org.freedesktop.home1.BadPassword";
pub const BUS_ERROR_BAD_RECOVERY_KEY: &str = "org.freedesktop.home1.BadRecoveryKey";
pub const BUS_ERROR_LOW_PASSWORD_QUALITY: &str = "org.freedesktop.home1.LowPasswordQuality";
pub const BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN: &str = "org.freedesktop.home1.BadPasswordAndNoToken";
pub const BUS_ERROR_TOKEN_PIN_NEEDED: &str = "org.freedesktop.home1.TokenPinNeeded";
pub const BUS_ERROR_TOKEN_PROTECTED_AUTHENTICATION_PATH_NEEDED: &str =
    "org.freedesktop.home1.TokenProtectedAuthenticationPathNeeded";
pub const BUS_ERROR_TOKEN_USER_PRESENCE_NEEDED: &str =
    "org.freedesktop.home1.TokenUserPresenceNeeded";
pub const BUS_ERROR_TOKEN_USER_VERIFICATION_NEEDED: &str =
    "org.freedesktop.home1.TokenUserVerificationNeeded";
pub const BUS_ERROR_TOKEN_ACTION_TIMEOUT: &str = "org.freedesktop.home1.TokenActionTimeout";
pub const BUS_ERROR_TOKEN_PIN_LOCKED: &str = "org.freedesktop.home1.TokenPinLocked";
pub const BUS_ERROR_TOKEN_BAD_PIN: &str = "org.freedesktop.home1.BadPin";
pub const BUS_ERROR_TOKEN_BAD_PIN_FEW_TRIES_LEFT: &str = "org.freedesktop.home1.BadPinFewTriesLeft";
pub const BUS_ERROR_TOKEN_BAD_PIN_ONE_TRY_LEFT: &str = "org.freedesktop.home1.BadPinOneTryLeft";
pub const BUS_ERROR_BAD_SIGNATURE: &str = "org.freedesktop.home1.BadSignature";
pub const BUS_ERROR_HOME_RECORD_MISMATCH: &str = "org.freedesktop.home1.RecordMismatch";
pub const BUS_ERROR_HOME_RECORD_DOWNGRADE: &str = "org.freedesktop.home1.RecordDowngrade";
pub const BUS_ERROR_HOME_RECORD_SIGNED: &str = "org.freedesktop.home1.RecordSigned";
pub const BUS_ERROR_BAD_HOME_SIZE: &str = "org.freedesktop.home1.BadHomeSize";
pub const BUS_ERROR_NO_PRIVATE_KEY: &str = "org.freedesktop.home1.NoPrivateKey";
pub const BUS_ERROR_HOME_LOCKED: &str = "org.freedesktop.home1.HomeLocked";
pub const BUS_ERROR_HOME_NOT_LOCKED: &str = "org.freedesktop.home1.HomeNotLocked";
pub const BUS_ERROR_NO_DISK_SPACE: &str = "org.freedesktop.home1.NoDiskSpace";
pub const BUS_ERROR_TOO_MANY_OPERATIONS: &str = "org.freedesktop.home1.TooManyOperations";
pub const BUS_ERROR_AUTHENTICATION_LIMIT_HIT: &str = "org.freedesktop.home1.AuthenticationLimitHit";
pub const BUS_ERROR_HOME_CANT_AUTHENTICATE: &str = "org.freedesktop.home1.HomeCantAuthenticate";
pub const BUS_ERROR_HOME_IN_USE: &str = "org.freedesktop.home1.HomeInUse";
pub const BUS_ERROR_REBALANCE_NOT_NEEDED: &str = "org.freedesktop.home1.RebalanceNotNeeded";
pub const BUS_ERROR_HOME_NOT_REFERENCED: &str = "org.freedesktop.home1.HomeNotReferenced";
pub const BUS_ERROR_NO_SUCH_KEY: &str = "org.freedesktop.home1.NoSuchKey";
pub const BUS_ERROR_UNRECOGNIZED_HOME_FORMAT: &str = "org.freedesktop.home1.UnrecognizedHomeFormat";
pub const BUS_ERROR_NO_UPDATE_CANDIDATE: &str = "org.freedesktop.sysupdate1.NoCandidate";
