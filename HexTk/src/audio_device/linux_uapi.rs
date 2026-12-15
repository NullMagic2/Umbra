//! Module: hex_toolkit::audio_device::linux_uapi
//! Purpose: Isolate Linux ALSA control ABI records and external kernel ioctls.
//! Created: 2026-10-05
//! Architecture: Private Linux x86-64 LP64 ioctl boundary using independently written
//! sound/asound.h records, owned descriptors and initialized bounded buffers.
#![allow(unsafe_code)]
use super::{
    AUDIO_CONTROL_ENUMERATED_NAME_BYTES, AUDIO_CONTROL_EVENT_PAYLOAD_BYTES,
    AUDIO_CONTROL_EVENT_RECORD_BYTES, AUDIO_KERNEL_EVENT_BYTES, AudioControlChannelMapWriteHistory,
    AudioControlCharacterNode, AudioControlCurrentChannelMap, AudioControlEldObservation,
    AudioControlEnumeratedItem, AudioControlEvent, AudioControlEventChanges, AudioControlEventRead,
    AudioControlEventReadOutcome, AudioControlEventRecord, AudioControlEventReport,
    AudioControlEventSource, AudioControlId, AudioControlInfo, AudioControlIntegerRange,
    AudioControlInterface, AudioControlJackObservation, AudioControlLockAction, AudioControlNode,
    AudioControlOpenMode, AudioControlPcmAssociation, AudioControlPcmDiscoveryHistory,
    AudioControlPcmEndpointId, AudioControlPcmEndpointInfo, AudioControlPcmProbe,
    AudioControlProtocol, AudioControlTlv, AudioControlType, AudioControlValues, AudioDeviceCard,
    AudioDeviceError, AudioKernelEventDatagram, AudioPeerCredentials, MAX_AUDIO_CONTROL_CARD_INDEX,
    MAX_AUDIO_CONTROL_EVENTS, MAX_AUDIO_CONTROL_TLV_BYTES, MAX_AUDIO_CONTROL_VALUES,
    validate_channel_map_association, validate_channel_map_info, validate_eld_association,
    validate_readable,
};
use crate::audio_channel_map::AudioChannelMapPosition;
use crate::audio_inventory::AudioNodeMetadata;
use crate::audio_pcm::{
    AudioPcmDirection, AudioPcmEndpoint, AudioPcmInfo, KernelRecord, MAX_AUDIO_PCM_DEVICE_INDEX,
    declare_kernel_record, kernel_records_bytes,
};
use crate::identity::OwnerId;
use std::ffi::{c_int, c_long, c_ulong};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use std::os::fd::AsRawFd;
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::PathBuf;

const DEVICE_DIRECTORY: &str = "/dev/snd";
const CONTROL_NODE_PREFIX: &str = "controlC";
const ELEMENT_NAME_BYTES: usize = super::AUDIO_CONTROL_ID_NAME_BYTES;
const INFO_PAYLOAD_BYTES: usize = 128;
const INFO_LONG_WORDS: usize = INFO_PAYLOAD_BYTES / std::mem::size_of::<c_long>();
const INFO_RESERVED_BYTES: usize = 64;
const NATIVE_LONG_BYTES: usize = std::mem::size_of::<c_long>();
const ENUMERATED_ITEMS_OFFSET: usize = 0;
const ENUMERATED_ITEM_OFFSET: usize = ENUMERATED_ITEMS_OFFSET + SCALAR_BYTES;
const ENUMERATED_NAME_OFFSET: usize = ENUMERATED_ITEM_OFFSET + SCALAR_BYTES;
const VALUE_RESERVED_BYTES: usize = 128;
const LIST_RESERVED_BYTES: usize = 50;
const LIST_TAIL_PADDING_BYTES: usize = 6;
const CARD_ID_BYTES: usize = super::AUDIO_CONTROL_CARD_ID_BYTES;
const CARD_NAME_BYTES: usize = 32;
const CARD_LONG_NAME_BYTES: usize = 80;
const CARD_COMPONENT_BYTES: usize = 128;
const CONTROL_PROTOCOL_MAJOR: u16 = 2;
const CONTROL_PROTOCOL_MINOR: u8 = 0;
const PROTOCOL_PATCH_BITS: u32 = 8;
const PROTOCOL_MINOR_BITS: u32 = 8;
const PROTOCOL_BYTE_MASK: u32 = 0xff;
const PROTOCOL_MAJOR_SHIFT: u32 = PROTOCOL_PATCH_BITS + PROTOCOL_MINOR_BITS;
const INTERFACE_CARD: i32 = 0;
const INTERFACE_HWDEP: i32 = 1;
const INTERFACE_MIXER: i32 = 2;
const INTERFACE_PCM: i32 = 3;
const INTERFACE_RAWMIDI: i32 = 4;
const INTERFACE_TIMER: i32 = 5;
const INTERFACE_SEQUENCER: i32 = 6;
const TYPE_BOOLEAN: i32 = 1;
const TYPE_INTEGER: i32 = 2;
const TYPE_ENUMERATED: i32 = 3;
const TYPE_BYTES: i32 = 4;
const TYPE_IEC958: i32 = 5;
const TYPE_INTEGER64: i32 = 6;
pub(super) const ACCESS_READ: u32 = 1;
pub(super) const ACCESS_WRITE: u32 = 1 << 1;
pub(super) const ACCESS_TLV_READ: u32 = 1 << 4;
pub(super) const ACCESS_INACTIVE: u32 = 1 << 8;
pub(super) const ACCESS_LOCK: u32 = 1 << 9;
pub(super) const ACCESS_OWNER: u32 = 1 << 10;
const OPEN_NONBLOCK: i32 = 0o4000;
const OPEN_NOFOLLOW: i32 = 0o400000;
const IOC_NUMBER_BITS: u32 = 8;
const IOC_TYPE_BITS: u32 = 8;
const IOC_SIZE_BITS: u32 = 14;
const IOC_TYPE_SHIFT: u32 = IOC_NUMBER_BITS;
const IOC_SIZE_SHIFT: u32 = IOC_TYPE_SHIFT + IOC_TYPE_BITS;
const IOC_DIRECTION_SHIFT: u32 = IOC_SIZE_SHIFT + IOC_SIZE_BITS;
const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;
const IOC_CONTROL_TYPE: u8 = b'U';
const OP_PROTOCOL: u8 = 0x00;
const OP_CARD_INFO: u8 = 0x01;
const OP_ELEMENT_LIST: u8 = 0x10;
const OP_ELEMENT_INFO: u8 = 0x11;
const OP_ELEMENT_READ: u8 = 0x12;
const OP_ELEMENT_WRITE: u8 = 0x13;
const OP_ELEMENT_LOCK: u8 = 0x14;
const OP_ELEMENT_UNLOCK: u8 = 0x15;
const OP_SUBSCRIBE_EVENTS: u8 = 0x16;
const OP_TLV_READ: u8 = 0x1a;
const OP_PCM_NEXT_DEVICE: u8 = 0x30;
const OP_PCM_INFO: u8 = 0x31;
const PCM_STREAM_PLAYBACK: i32 = 0;
const PCM_STREAM_CAPTURE: i32 = 1;
const PCM_NO_MORE_DEVICES: i32 = -1;
const PCM_ID_BYTES: usize = 64;
const PCM_NAME_BYTES: usize = 80;
const PCM_SUBDEVICE_NAME_BYTES: usize = 32;
const PCM_SYNC_PADDING_BYTES: usize = 16;
const PCM_INFO_RESERVED_BYTES: usize = 64;
const PCM_INFO_RECORD_BYTES: usize = 288;
const TLV_HEADER_WORDS: usize = 2;
const TLV_WORD_BYTES: usize = std::mem::size_of::<u32>();
const TLV_STORAGE_WORDS: usize = MAX_AUDIO_CONTROL_TLV_BYTES / TLV_WORD_BYTES;
const TLV_IOCTL_HEADER_BYTES: usize = TLV_HEADER_WORDS * TLV_WORD_BYTES;
const EVENT_TYPE_ELEMENT: i32 = 0;
const EVENT_MASK_VALUE: u32 = 1;
const EVENT_MASK_INFO: u32 = 1 << 1;
const EVENT_MASK_ADD: u32 = 1 << 2;
const EVENT_MASK_TLV: u32 = 1 << 3;
const EVENT_MASK_REMOVE: u32 = u32::MAX;
const EVENT_KNOWN_MASK: u32 = EVENT_MASK_VALUE | EVENT_MASK_INFO | EVENT_MASK_ADD | EVENT_MASK_TLV;
const SCALAR_BYTES: usize = std::mem::size_of::<u32>();
const EVENT_TYPE_OFFSET: usize = 0;
const EVENT_MASK_OFFSET: usize = EVENT_TYPE_OFFSET + SCALAR_BYTES;
const EVENT_ELEMENT_OFFSET: usize = EVENT_MASK_OFFSET + SCALAR_BYTES;
const EVENT_PAYLOAD_OFFSET: usize = EVENT_TYPE_OFFSET + SCALAR_BYTES;
const EVENT_RECORD_BYTES: usize = AUDIO_CONTROL_EVENT_RECORD_BYTES;
const EVENT_BUFFER_BYTES: usize = EVENT_RECORD_BYTES * MAX_AUDIO_CONTROL_EVENTS;
const ELEMENT_NUMID_OFFSET: usize = 0;
const ELEMENT_INTERFACE_OFFSET: usize = ELEMENT_NUMID_OFFSET + SCALAR_BYTES;
const ELEMENT_DEVICE_OFFSET: usize = ELEMENT_INTERFACE_OFFSET + SCALAR_BYTES;
const ELEMENT_SUBDEVICE_OFFSET: usize = ELEMENT_DEVICE_OFFSET + SCALAR_BYTES;
const ELEMENT_NAME_OFFSET: usize = ELEMENT_SUBDEVICE_OFFSET + SCALAR_BYTES;
const ELEMENT_INDEX_OFFSET: usize = ELEMENT_NAME_OFFSET + ELEMENT_NAME_BYTES;
const ERRNO_OPERATION_NOT_PERMITTED: i32 = 1;
const ERRNO_NO_ENTRY: i32 = 2;
const ERRNO_NO_DEVICE_ADDRESS: i32 = 6;
const ERRNO_NO_DEVICE: i32 = 19;

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RawElementId {
    pub(crate) numid: u32,
    pub(crate) interface: i32,
    pub(crate) device: u32,
    pub(crate) subdevice: u32,
    pub(crate) name: [u8; ELEMENT_NAME_BYTES],
    pub(crate) index: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RawPcmIdentity {
    pub(super) id: [u8; PCM_ID_BYTES],
    pub(super) name: [u8; PCM_NAME_BYTES],
    device_class: i32,
    device_subclass: i32,
}
// Independent Linux v6.12 snd_pcm_info layout. Control INFO accepts the three
// selection fields as input and returns initialized inline data, without pointers.

#[repr(C)]
struct RawControlPcmInfo {
    device: u32,
    subdevice: u32,
    stream: i32,
    card: i32,
    id: [u8; PCM_ID_BYTES],
    name: [u8; PCM_NAME_BYTES],
    subdevice_name: [u8; PCM_SUBDEVICE_NAME_BYTES],
    device_class: i32,
    device_subclass: i32,
    subdevices_total: u32,
    subdevices_available: u32,
    synchronization_padding: [u8; PCM_SYNC_PADDING_BYTES],
    reserved: [u8; PCM_INFO_RESERVED_BYTES],
}

impl RawControlPcmInfo {
    fn for_endpoint(endpoint: AudioPcmEndpoint, subdevice: u32) -> Self {
        Self {
            device: endpoint.device_index,
            subdevice,
            stream: pcm_stream(endpoint.direction),
            card: 0,
            id: [0; PCM_ID_BYTES],
            name: [0; PCM_NAME_BYTES],
            subdevice_name: [0; PCM_SUBDEVICE_NAME_BYTES],
            device_class: 0,
            device_subclass: 0,
            subdevices_total: 0,
            subdevices_available: 0,
            synchronization_padding: [0; PCM_SYNC_PADDING_BYTES],
            reserved: [0; PCM_INFO_RESERVED_BYTES],
        }
    }
}

impl RawElementId {
    const EMPTY: Self = Self {
        numid: 0,
        interface: 0,
        device: 0,
        subdevice: 0,
        name: [0; ELEMENT_NAME_BYTES],
        index: 0,
    };

    fn same_key(&self, other: &Self) -> bool {
        self.numid == other.numid
            && self.interface == other.interface
            && self.device == other.device
            && self.subdevice == other.subdevice
            && self.index == other.index
            && terminated_bytes(&self.name) == terminated_bytes(&other.name)
    }
}

#[repr(C)]
struct RawCardInfo {
    card: c_int,
    padding: c_int,
    id: [u8; CARD_ID_BYTES],
    driver: [u8; CARD_ID_BYTES],
    name: [u8; CARD_NAME_BYTES],
    long_name: [u8; CARD_LONG_NAME_BYTES],
    reserved: [u8; CARD_ID_BYTES],
    mixer_name: [u8; CARD_LONG_NAME_BYTES],
    components: [u8; CARD_COMPONENT_BYTES],
}

impl RawCardInfo {
    fn empty() -> Self {
        Self {
            card: 0,
            padding: 0,
            id: [0; CARD_ID_BYTES],
            driver: [0; CARD_ID_BYTES],
            name: [0; CARD_NAME_BYTES],
            long_name: [0; CARD_LONG_NAME_BYTES],
            reserved: [0; CARD_ID_BYTES],
            mixer_name: [0; CARD_LONG_NAME_BYTES],
            components: [0; CARD_COMPONENT_BYTES],
        }
    }
}

#[repr(C)]
struct RawElementList {
    offset: u32,
    space: u32,
    used: u32,
    count: u32,
    ids: *mut RawElementId,
    reserved: [u8; LIST_RESERVED_BYTES],
    tail_padding: [u8; LIST_TAIL_PADDING_BYTES],
}

impl RawElementList {
    fn empty() -> Self {
        Self {
            offset: 0,
            space: 0,
            used: 0,
            count: 0,
            ids: std::ptr::null_mut(),
            reserved: [0; LIST_RESERVED_BYTES],
            tail_padding: [0; LIST_TAIL_PADDING_BYTES],
        }
    }
}

/// The ELEM_LIST layout a caller node sees: the pids pointer slot stays zero and the ids travel
/// as a separate byte slice, so no address crosses the node boundary.
#[repr(C)]
struct RawNodeElementList {
    offset: u32,
    space: u32,
    used: u32,
    count: u32,
    pointer_slot: u64,
    reserved: [u8; LIST_RESERVED_BYTES],
    tail_padding: [u8; LIST_TAIL_PADDING_BYTES],
}

impl RawNodeElementList {
    fn from_list(list: &RawElementList) -> Self {
        Self {
            offset: list.offset,
            space: list.space,
            used: list.used,
            count: list.count,
            pointer_slot: 0,
            reserved: list.reserved,
            tail_padding: list.tail_padding,
        }
    }

    fn update(&self, list: &mut RawElementList) {
        list.offset = self.offset;
        list.space = self.space;
        list.used = self.used;
        list.count = self.count;
        list.reserved = self.reserved;
        list.tail_padding = self.tail_padding;
    }
}

declare_kernel_record!(RawNodeElementList {
    offset,
    space,
    used,
    count,
    pointer_slot,
    reserved,
    tail_padding,
});
declare_kernel_record!(RawElementId {
    numid,
    interface,
    device,
    subdevice,
    name,
    index,
});
declare_kernel_record!(RawControlPcmInfo {
    device,
    subdevice,
    stream,
    card,
    id,
    name,
    subdevice_name,
    device_class,
    device_subclass,
    subdevices_total,
    subdevices_available,
    synchronization_padding,
    reserved,
});
declare_kernel_record!(RawCardInfo {
    card,
    padding,
    id,
    driver,
    name,
    long_name,
    reserved,
    mixer_name,
    components,
});
declare_kernel_record!(RawElementInfo {
    id,
    kind,
    access,
    count,
    owner,
    value,
    reserved,
});
declare_kernel_record!(RawElementValue {
    id,
    indirect,
    alignment_padding,
    value,
    reserved,
});
declare_kernel_record!(RawControlTlv {
    numid,
    length,
    words
});

/// Owned control descriptor: a native /dev/snd controlC file or a caller node.
enum ControlDescriptor {
    Native(File),
    Node(Box<dyn AudioControlCharacterNode>),
}
// The ABI info union is exactly 128 bytes aligned as signed long; primitive words allow any
// bit pattern. Integer uses native longs, Enumerated its unsigned-int fields and inline name.

#[repr(C)]
struct RawElementInfo {
    id: RawElementId,
    kind: c_int,
    access: u32,
    count: u32,
    owner: c_int,
    value: [c_long; INFO_LONG_WORDS],
    reserved: [u8; INFO_RESERVED_BYTES],
}

impl RawElementInfo {
    fn for_id(id: RawElementId) -> Self {
        Self {
            id,
            kind: 0,
            access: 0,
            count: 0,
            owner: 0,
            value: [0; INFO_LONG_WORDS],
            reserved: [0; INFO_RESERVED_BYTES],
        }
    }

    fn enumerated_items(&self) -> u32 {
        native_scalar(&self.value, ENUMERATED_ITEMS_OFFSET)
    }

    fn enumerated_item(&self) -> u32 {
        native_scalar(&self.value, ENUMERATED_ITEM_OFFSET)
    }

    fn request_enumerated_item(&mut self, index: u32) {
        set_native_scalar(&mut self.value, ENUMERATED_ITEM_OFFSET, index);
    }

    fn enumerated_name(&self) -> [u8; AUDIO_CONTROL_ENUMERATED_NAME_BYTES] {
        let mut name = [0; AUDIO_CONTROL_ENUMERATED_NAME_BYTES];
        for (index, byte) in name.iter_mut().enumerate() {
            let offset = ENUMERATED_NAME_OFFSET + index;
            *byte =
                self.value[offset / NATIVE_LONG_BYTES].to_ne_bytes()[offset % NATIVE_LONG_BYTES];
        }
        name
    }
}
// The supported long[128] union variant occupies the entire x86-64 value union.
// Explicit indirect-padding bytes keep every byte passed to the kernel initialized.

#[repr(C)]
struct RawElementValue {
    id: RawElementId,
    indirect: u32,
    alignment_padding: u32,
    value: [c_long; MAX_AUDIO_CONTROL_VALUES],
    reserved: [u8; VALUE_RESERVED_BYTES],
}

impl RawElementValue {
    fn for_id(id: RawElementId) -> Self {
        Self {
            id,
            indirect: 0,
            alignment_padding: 0,
            value: [0; MAX_AUDIO_CONTROL_VALUES],
            reserved: [0; VALUE_RESERVED_BYTES],
        }
    }

    fn enumerated_item(&self, slot: usize) -> u32 {
        native_scalar(&self.value, slot * SCALAR_BYTES)
    }

    fn set_enumerated_item(&mut self, slot: usize, index: u32) {
        set_native_scalar(&mut self.value, slot * SCALAR_BYTES, index);
    }
}

// Callers use fixed protocol offsets or validated slots below 128; four-byte fields never
// straddle a long word on x86-64, so byte conversion keeps both 32-bit choices per long.
fn native_scalar(words: &[c_long], offset: usize) -> u32 {
    let word = words[offset / NATIVE_LONG_BYTES].to_ne_bytes();
    let start = offset % NATIVE_LONG_BYTES;
    let mut bytes = [0; SCALAR_BYTES];
    bytes.copy_from_slice(&word[start..start + SCALAR_BYTES]);
    u32::from_ne_bytes(bytes)
}

fn set_native_scalar(words: &mut [c_long], offset: usize, value: u32) {
    let slot = &mut words[offset / NATIVE_LONG_BYTES];
    let mut bytes = slot.to_ne_bytes();
    let start = offset % NATIVE_LONG_BYTES;
    bytes[start..start + SCALAR_BYTES].copy_from_slice(&value.to_ne_bytes());
    *slot = c_long::from_ne_bytes(bytes);
}
// Only the first two scalar words form the encoded snd_ctl_tlv ioctl header.
// Its flexible array is represented by bounded initialized inline storage.

#[repr(C)]
struct RawControlTlv {
    numid: u32,
    length: u32,
    words: [u32; TLV_STORAGE_WORDS],
}

impl RawControlTlv {
    fn for_id(numid: u32) -> Self {
        Self {
            numid,
            length: MAX_AUDIO_CONTROL_TLV_BYTES as u32,
            words: [0; TLV_STORAGE_WORDS],
        }
    }
}
// Protocol layout requirements, compiled only for the supported ABI. These are
// implementation guards, not executed tests or certification of a kernel driver.
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
const _: () = {
    const ELEMENT_ID_BYTES: usize = 64;
    const CARD_INFO_BYTES: usize = 376;
    const ELEMENT_LIST_BYTES: usize = 80;
    const ELEMENT_INFO_BYTES: usize = 272;
    const ELEMENT_VALUE_BYTES: usize = 1_224;
    const NATIVE_LONG_BYTES: usize = 8;
    assert!(std::mem::size_of::<c_long>() == NATIVE_LONG_BYTES);
    assert!(std::mem::size_of::<RawElementId>() == ELEMENT_ID_BYTES);
    assert!(std::mem::size_of::<RawCardInfo>() == CARD_INFO_BYTES);
    assert!(std::mem::size_of::<RawElementList>() == ELEMENT_LIST_BYTES);
    assert!(std::mem::size_of::<RawNodeElementList>() == ELEMENT_LIST_BYTES);
    assert!(std::mem::size_of::<RawElementInfo>() == ELEMENT_INFO_BYTES);
    assert!(std::mem::size_of::<RawElementValue>() == ELEMENT_VALUE_BYTES);
    assert!(std::mem::size_of::<RawControlPcmInfo>() == PCM_INFO_RECORD_BYTES);
    assert!(std::mem::align_of::<RawControlPcmInfo>() == std::mem::align_of::<u32>());
    assert!(ENUMERATED_NAME_OFFSET + AUDIO_CONTROL_ENUMERATED_NAME_BYTES <= INFO_PAYLOAD_BYTES);
    assert!(
        MAX_AUDIO_CONTROL_VALUES * SCALAR_BYTES
            <= std::mem::size_of::<RawElementValue>()
                - ELEMENT_ID_BYTES
                - std::mem::size_of::<u32>() * 2
                - VALUE_RESERVED_BYTES
    );
    assert!(AUDIO_CONTROL_EVENT_PAYLOAD_BYTES == SCALAR_BYTES + ELEMENT_ID_BYTES);
    assert!(EVENT_RECORD_BYTES == SCALAR_BYTES + AUDIO_CONTROL_EVENT_PAYLOAD_BYTES);
    assert!(
        std::mem::size_of::<RawControlTlv>()
            == TLV_IOCTL_HEADER_BYTES + MAX_AUDIO_CONTROL_TLV_BYTES
    );
};

const fn request(direction: u32, operation: u8, size: usize) -> c_ulong {
    ((direction << IOC_DIRECTION_SHIFT)
        | ((IOC_CONTROL_TYPE as u32) << IOC_TYPE_SHIFT)
        | ((size as u32) << IOC_SIZE_SHIFT)
        | (operation as u32)) as c_ulong
}
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
unsafe extern "C" {
    // Standard system runtime entry point, not a bundled audio implementation.
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

fn driver_ioctl<T: KernelRecord>(
    descriptor: &mut ControlDescriptor,
    direction: u32,
    operation: u8,
    argument: &mut T,
    description: &'static str,
) -> Result<(), AudioDeviceError> {
    let size = std::mem::size_of::<T>();
    driver_ioctl_sized(
        descriptor,
        request(direction, operation, size),
        argument,
        description,
    )
}

// The TLV READ request encodes only the two-word header size; the kernel reads at most the
// advertised length into the 4096 initialized payload bytes that follow. No TLV WRITE exists.
fn driver_tlv_read(
    descriptor: &mut ControlDescriptor,
    argument: &mut RawControlTlv,
) -> Result<(), AudioDeviceError> {
    let command = request(IOC_READ | IOC_WRITE, OP_TLV_READ, TLV_IOCTL_HEADER_BYTES);
    driver_ioctl_sized(descriptor, command, argument, "read control TLV metadata")
}

// Every ALSA control request number fits the 32-bit _IOC encoding (2+14+8+8 bits).
fn driver_ioctl_sized<T: KernelRecord>(
    descriptor: &mut ControlDescriptor,
    command: c_ulong,
    argument: &mut T,
    description: &'static str,
) -> Result<(), AudioDeviceError> {
    match descriptor {
        ControlDescriptor::Native(file) => native_ioctl(file, command, argument, description),
        ControlDescriptor::Node(node) => node
            .ioctl(command as u32, argument.record_bytes())
            .map_err(|source| io_error(description, source)),
    }
}

fn native_ioctl<T>(
    file: &File,
    command: c_ulong,
    argument: &mut T,
    description: &'static str,
) -> Result<(), AudioDeviceError> {
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        // SAFETY: each caller pairs a fixed ALSA control op with its exact repr(C) record.
        // The descriptor stays open; argument and list storage are initialized, unique, stationary.
        let result = unsafe { ioctl(file.as_raw_fd(), command, argument as *mut T) };
        if result < 0 {
            return Err(io_error(description, io::Error::last_os_error()));
        }
        Ok(())
    }
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    {
        let _ = (file, command, argument, description);
        Err(AudioDeviceError::UnsupportedPlatform)
    }
}

pub(super) fn terminated_bytes(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len())]
}

fn owned_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(terminated_bytes(bytes)).into_owned()
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    let mut value = [0; SCALAR_BYTES];
    value.copy_from_slice(&bytes[offset..offset + SCALAR_BYTES]);
    u32::from_ne_bytes(value)
}

fn parse_element(bytes: &[u8]) -> RawElementId {
    let mut name = [0; ELEMENT_NAME_BYTES];
    name.copy_from_slice(&bytes[ELEMENT_NAME_OFFSET..ELEMENT_INDEX_OFFSET]);
    RawElementId {
        numid: read_u32(bytes, ELEMENT_NUMID_OFFSET),
        interface: read_u32(bytes, ELEMENT_INTERFACE_OFFSET) as i32,
        device: read_u32(bytes, ELEMENT_DEVICE_OFFSET),
        subdevice: read_u32(bytes, ELEMENT_SUBDEVICE_OFFSET),
        name,
        index: read_u32(bytes, ELEMENT_INDEX_OFFSET),
    }
}

fn parse_event(bytes: &[u8], owner: OwnerId) -> Result<AudioControlEvent, AudioDeviceError> {
    let event_type = read_u32(bytes, EVENT_TYPE_OFFSET) as i32;
    if event_type != EVENT_TYPE_ELEMENT {
        let mut payload = [0; AUDIO_CONTROL_EVENT_PAYLOAD_BYTES];
        payload.copy_from_slice(&bytes[EVENT_PAYLOAD_OFFSET..EVENT_RECORD_BYTES]);
        return Ok(AudioControlEvent::Unknown {
            event_type,
            payload,
        });
    }
    let raw = parse_element(&bytes[EVENT_ELEMENT_OFFSET..EVENT_RECORD_BYTES]);
    if raw.numid == 0 {
        return Err(AudioDeviceError::MalformedResponse);
    }
    let id = AudioControlId { owner, raw };
    let mask = read_u32(bytes, EVENT_MASK_OFFSET);
    if mask == EVENT_MASK_REMOVE {
        return Ok(AudioControlEvent::Removed { id });
    }
    Ok(AudioControlEvent::Element {
        id,
        changes: AudioControlEventChanges {
            value: mask & EVENT_MASK_VALUE != 0,
            info: mask & EVENT_MASK_INFO != 0,
            added: mask & EVENT_MASK_ADD != 0,
            tlv: mask & EVENT_MASK_TLV != 0,
            unknown_mask: mask & !EVENT_KNOWN_MASK,
        },
    })
}

pub(super) fn control_interface(value: i32) -> AudioControlInterface {
    match value {
        INTERFACE_CARD => AudioControlInterface::Card,
        INTERFACE_HWDEP => AudioControlInterface::HardwareDependent,
        INTERFACE_MIXER => AudioControlInterface::Mixer,
        INTERFACE_PCM => AudioControlInterface::Pcm,
        INTERFACE_RAWMIDI => AudioControlInterface::RawMidi,
        INTERFACE_TIMER => AudioControlInterface::Timer,
        INTERFACE_SEQUENCER => AudioControlInterface::Sequencer,
        other => AudioControlInterface::Unknown(other),
    }
}

fn control_type(value: i32) -> AudioControlType {
    match value {
        TYPE_BOOLEAN => AudioControlType::Boolean,
        TYPE_INTEGER => AudioControlType::Integer,
        TYPE_ENUMERATED => AudioControlType::Enumerated,
        TYPE_BYTES => AudioControlType::Bytes,
        TYPE_IEC958 => AudioControlType::Iec958,
        TYPE_INTEGER64 => AudioControlType::Integer64,
        other => AudioControlType::Unknown(other),
    }
}

fn ensure_platform() -> Result<(), AudioDeviceError> {
    if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )) {
        Ok(())
    } else {
        Err(AudioDeviceError::UnsupportedPlatform)
    }
}

pub(super) fn discover() -> Result<Vec<AudioControlNode>, AudioDeviceError> {
    ensure_platform()?;
    let directory = match fs::read_dir(DEVICE_DIRECTORY) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io_error("discover control directory", source)),
    };
    let mut nodes = Vec::new();
    for entry in directory {
        let entry = entry.map_err(|source| io_error("read control directory", source))?;
        let name = entry.file_name();
        let Some(index) = name
            .to_str()
            .and_then(|name| name.strip_prefix(CONTROL_NODE_PREFIX))
        else {
            continue;
        };
        if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(card_index) = index.parse::<u32>() else {
            continue;
        };
        if card_index > MAX_AUDIO_CONTROL_CARD_INDEX {
            continue;
        }
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            let file_type = entry.file_type();
            let file_type =
                file_type.map_err(|source| io_error("inspect discovered control node", source))?;
            if !file_type.is_char_device() {
                continue;
            }
        }
        nodes.push(AudioControlNode {
            card_index,
            path: entry.path(),
        });
    }
    nodes.sort_unstable_by_key(|node| node.card_index);
    Ok(nodes)
}

fn io_error(operation: &'static str, source: io::Error) -> AudioDeviceError {
    AudioDeviceError::Io { operation, source }
}

fn is_errno(error: &AudioDeviceError, errno: i32) -> bool {
    matches!(error, AudioDeviceError::Io { source, .. } if source.raw_os_error() == Some(errno))
}

fn control_path(card_index: u32) -> PathBuf {
    PathBuf::from(DEVICE_DIRECTORY).join(format!("{CONTROL_NODE_PREFIX}{card_index}"))
}

pub(super) struct ControlHandle {
    descriptor: ControlDescriptor,
    owner: OwnerId,
    mode: AudioControlOpenMode,
    pub(super) card: AudioDeviceCard,
    pub(super) protocol: AudioControlProtocol,
    pub(super) events_subscribed: bool,
}

impl ControlHandle {
    fn admit_card(card_index: u32) -> Result<(), AudioDeviceError> {
        ensure_platform()?;
        if card_index > MAX_AUDIO_CONTROL_CARD_INDEX {
            return Err(AudioDeviceError::InvalidCardIndex);
        }
        Ok(())
    }

    pub(super) fn open(
        card_index: u32,
        mode: AudioControlOpenMode,
    ) -> Result<Self, AudioDeviceError> {
        Self::admit_card(card_index)?;
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(mode == AudioControlOpenMode::ReadWrite);
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        options.custom_flags(OPEN_NONBLOCK | OPEN_NOFOLLOW);
        let file = options
            .open(control_path(card_index))
            .map_err(|source| io_error("open control card", source))?;
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            let metadata = file
                .metadata()
                .map_err(|source| io_error("inspect control node", source))?;
            if !metadata.file_type().is_char_device() {
                return Err(AudioDeviceError::NotCharacterDevice);
            }
        }
        Self::identify(ControlDescriptor::Native(file), card_index, mode)
    }

    pub(super) fn open_node(
        card_index: u32,
        mode: AudioControlOpenMode,
        node: Box<dyn AudioControlCharacterNode>,
    ) -> Result<Self, AudioDeviceError> {
        Self::admit_card(card_index)?;
        Self::identify(ControlDescriptor::Node(node), card_index, mode)
    }

    /// PVERSION then CARD_INFO, in the native open order; the card index must match exactly.
    fn identify(
        mut descriptor: ControlDescriptor,
        card_index: u32,
        mode: AudioControlOpenMode,
    ) -> Result<Self, AudioDeviceError> {
        let mut version: c_int = 0;
        driver_ioctl(
            &mut descriptor,
            IOC_READ,
            OP_PROTOCOL,
            &mut version,
            "read control protocol",
        )?;
        let version = u32::try_from(version).map_err(|_| AudioDeviceError::IncompatibleProtocol)?;
        let protocol = AudioControlProtocol {
            major: (version >> PROTOCOL_MAJOR_SHIFT) as u16,
            minor: ((version >> PROTOCOL_PATCH_BITS) & PROTOCOL_BYTE_MASK) as u8,
            patch: (version & PROTOCOL_BYTE_MASK) as u8,
        };
        if protocol.major != CONTROL_PROTOCOL_MAJOR || protocol.minor != CONTROL_PROTOCOL_MINOR {
            return Err(AudioDeviceError::IncompatibleProtocol);
        }
        let mut raw = RawCardInfo::empty();
        driver_ioctl(
            &mut descriptor,
            IOC_READ,
            OP_CARD_INFO,
            &mut raw,
            "read card identity",
        )?;
        if u32::try_from(raw.card) != Ok(card_index) {
            return Err(AudioDeviceError::MalformedResponse);
        }
        let card = AudioDeviceCard {
            card_index,
            id: owned_text(&raw.id),
            driver: owned_text(&raw.driver),
            name: owned_text(&raw.name),
            long_name: owned_text(&raw.long_name),
            mixer_name: owned_text(&raw.mixer_name),
            components: owned_text(&raw.components),
        };
        let owner = OwnerId::new();
        Ok(Self {
            descriptor,
            owner,
            mode,
            card,
            protocol,
            events_subscribed: false,
        })
    }

    pub(super) fn node_metadata(&self) -> Result<AudioNodeMetadata, AudioDeviceError> {
        let ControlDescriptor::Native(file) = &self.descriptor else {
            return Err(AudioDeviceError::NotCharacterDevice);
        };
        AudioNodeMetadata::from_open_file(file, control_path(self.card.card_index))
            .map_err(|source| io_error("inspect opened control identity", source))
    }

    pub(super) fn event_source(&self) -> AudioControlEventSource {
        AudioControlEventSource {
            owner: self.owner,
            card_index: self.card.card_index,
        }
    }

    fn ioctl<T: KernelRecord>(
        &mut self,
        operation: u8,
        argument: &mut T,
        description: &'static str,
    ) -> Result<(), AudioDeviceError> {
        driver_ioctl(
            &mut self.descriptor,
            IOC_READ | IOC_WRITE,
            operation,
            argument,
            description,
        )
    }

    fn read_pcm_info(
        &mut self,
        endpoint: AudioPcmEndpoint,
        subdevice: u32,
    ) -> Result<AudioControlPcmEndpointInfo, AudioDeviceError> {
        let mut raw = RawControlPcmInfo::for_endpoint(endpoint, subdevice);
        self.ioctl(OP_PCM_INFO, &mut raw, "read control PCM endpoint")?;
        if u32::try_from(raw.card) != Ok(endpoint.card_index)
            || raw.device != endpoint.device_index
            || raw.stream != pcm_stream(endpoint.direction)
            || raw.subdevice != subdevice
            || raw.subdevice >= raw.subdevices_total
            || raw.subdevices_available > raw.subdevices_total
        {
            return Err(AudioDeviceError::MalformedResponse);
        }
        let identity = RawPcmIdentity {
            id: raw.id,
            name: raw.name,
            device_class: raw.device_class,
            device_subclass: raw.device_subclass,
        };
        let info = AudioPcmInfo {
            endpoint,
            subdevice: raw.subdevice,
            subdevices_total: raw.subdevices_total,
            subdevices_available: raw.subdevices_available,
            id: owned_text(&raw.id),
            name: owned_text(&raw.name),
            subdevice_name: owned_text(&raw.subdevice_name),
            device_class: raw.device_class,
            device_subclass: raw.device_subclass,
        };
        let id = AudioControlPcmEndpointId {
            owner: self.owner,
            endpoint,
            identity,
        };
        Ok(AudioControlPcmEndpointInfo { id, info })
    }

    pub(super) fn pcm_endpoint_info(
        &mut self,
        id: &AudioControlPcmEndpointId,
        subdevice: u32,
    ) -> Result<AudioControlPcmEndpointInfo, AudioDeviceError> {
        if id.owner != self.owner {
            return Err(AudioDeviceError::ForeignPcmEndpoint);
        }
        let observed = self.read_pcm_info(id.endpoint, subdevice)?;
        if observed.id.identity != id.identity {
            return Err(AudioDeviceError::PcmEndpointChanged {
                observed: Box::new(observed),
            });
        }
        Ok(observed)
    }

    pub(super) fn list_pcm_endpoints(
        &mut self,
    ) -> Result<Vec<AudioControlPcmProbe>, AudioDeviceError> {
        // Linux v6.12 sound/core/pcm.c: only INFO ENOENT means this direction has no
        // substreams. ENXIO may be removal, so it stops enumeration with the original error.
        let mut probes = Vec::new();
        let mut previous = PCM_NO_MORE_DEVICES;
        loop {
            let mut next = previous;
            driver_ioctl(
                &mut self.descriptor,
                IOC_READ,
                OP_PCM_NEXT_DEVICE,
                &mut next,
                "enumerate PCM devices",
            )?;
            if next == PCM_NO_MORE_DEVICES {
                return Ok(probes);
            }
            if next <= previous || next as u32 > MAX_AUDIO_PCM_DEVICE_INDEX {
                return Err(AudioDeviceError::MalformedResponse);
            }
            previous = next;
            for direction in [AudioPcmDirection::Playback, AudioPcmDirection::Capture] {
                let card_index = self.card.card_index;
                let endpoint = AudioPcmEndpoint {
                    card_index,
                    device_index: next as u32,
                    direction,
                };
                probes.push(match self.read_pcm_info(endpoint, 0) {
                    Ok(info) => AudioControlPcmProbe::Present(info),
                    Err(source) if is_errno(&source, ERRNO_NO_ENTRY) => {
                        AudioControlPcmProbe::Absent { endpoint, source }
                    }
                    Err(source) => return Err(source),
                });
            }
        }
    }

    /// list_pcm_endpoints keeping probes, attempt counts, end marker and stop error; increasing
    /// device numbers bound it to 256 devices and 512 probes.
    pub(super) fn pcm_discovery_history(&mut self) -> AudioControlPcmDiscoveryHistory {
        let mut history = AudioControlPcmDiscoveryHistory {
            probes: Vec::new(),
            enumeration_attempts: 0,
            probe_attempts: 0,
            end_marker: false,
            stop: None,
        };
        let mut previous = PCM_NO_MORE_DEVICES;
        loop {
            let mut next = previous;
            history.enumeration_attempts += 1;
            if let Err(error) = driver_ioctl(
                &mut self.descriptor,
                IOC_READ,
                OP_PCM_NEXT_DEVICE,
                &mut next,
                "enumerate PCM devices",
            ) {
                history.stop = Some(error);
                return history;
            }
            if next == PCM_NO_MORE_DEVICES {
                history.end_marker = true;
                return history;
            }
            if next <= previous || next as u32 > MAX_AUDIO_PCM_DEVICE_INDEX {
                history.stop = Some(AudioDeviceError::MalformedResponse);
                return history;
            }
            previous = next;
            for direction in [AudioPcmDirection::Playback, AudioPcmDirection::Capture] {
                let endpoint = AudioPcmEndpoint {
                    card_index: self.card.card_index,
                    device_index: next as u32,
                    direction,
                };
                history.probe_attempts += 1;
                match self.read_pcm_info(endpoint, 0) {
                    Ok(info) => history.probes.push(AudioControlPcmProbe::Present(info)),
                    Err(source) if is_errno(&source, ERRNO_NO_ENTRY) => history
                        .probes
                        .push(AudioControlPcmProbe::Absent { endpoint, source }),
                    Err(source) => {
                        history.stop = Some(source);
                        return history;
                    }
                }
            }
        }
    }

    /// ELEM_LIST over this descriptor; a native call points the record at ids (null when empty),
    /// a node gets the pointer-free record and ids as bytes.
    fn element_list(
        &mut self,
        list: &mut RawElementList,
        ids: &mut [RawElementId],
        description: &'static str,
    ) -> Result<(), AudioDeviceError> {
        match &mut self.descriptor {
            ControlDescriptor::Native(file) => {
                if !ids.is_empty() {
                    list.ids = ids.as_mut_ptr();
                }
                let command = request(
                    IOC_READ | IOC_WRITE,
                    OP_ELEMENT_LIST,
                    std::mem::size_of::<RawElementList>(),
                );
                native_ioctl(file, command, list, description)
            }
            ControlDescriptor::Node(node) => {
                let mut record = RawNodeElementList::from_list(list);
                node.element_list(record.record_bytes(), kernel_records_bytes(ids))
                    .map_err(|source| io_error(description, source))?;
                record.update(list);
                Ok(())
            }
        }
    }

    pub(super) fn list_controls(&mut self) -> Result<Vec<AudioControlId>, AudioDeviceError> {
        let mut query = RawElementList::empty();
        self.element_list(&mut query, &mut [], "count controls")?;
        let capacity = query.count;
        if capacity == 0 {
            return Ok(Vec::new());
        }
        let mut raw_ids = vec![RawElementId::EMPTY; capacity as usize];
        let mut list = RawElementList::empty();
        list.space = capacity;
        // The vector is initialized to space entries and neither moved nor
        // reallocated while the synchronous kernel list operation writes IDs.
        self.element_list(&mut list, &mut raw_ids, "enumerate controls")?;
        if list.used > capacity {
            return Err(AudioDeviceError::MalformedResponse);
        }
        if list.count > list.space || list.used != list.count {
            return Err(AudioDeviceError::CatalogChanged);
        }
        raw_ids.truncate(list.used as usize);
        if raw_ids.iter().any(|raw| raw.numid == 0) {
            return Err(AudioDeviceError::MalformedResponse);
        }
        Ok(raw_ids
            .into_iter()
            .map(|raw| AudioControlId {
                owner: self.owner,
                raw,
            })
            .collect())
    }

    fn query_info(
        &mut self,
        id: &AudioControlId,
        enumerated_item: u32,
    ) -> Result<RawElementInfo, AudioDeviceError> {
        if id.owner != self.owner {
            return Err(AudioDeviceError::ForeignControl);
        }
        let mut raw = RawElementInfo::for_id(id.raw);
        // INFO's enumerated item is the only union input; the ELEM_ADD bulk-name pointer and
        // length stay zero because this query always uses inline data.
        raw.request_enumerated_item(enumerated_item);
        match self.ioctl(OP_ELEMENT_INFO, &mut raw, "read control capabilities") {
            Err(error) if is_errno(&error, ERRNO_NO_ENTRY) => Err(AudioDeviceError::RemovedControl),
            Err(error) => Err(error),
            Ok(()) if !raw.id.same_key(&id.raw) => Err(AudioDeviceError::StaleControl),
            Ok(()) => Ok(raw),
        }
    }

    fn info_from_raw(
        id: &AudioControlId,
        raw: &RawElementInfo,
    ) -> Result<AudioControlInfo, AudioDeviceError> {
        let kind = control_type(raw.kind);
        let mut integer_range = None;
        let mut enumerated_item_count = None;
        if kind == AudioControlType::Integer {
            let range = AudioControlIntegerRange {
                minimum: raw.value[0] as i64,
                maximum: raw.value[1] as i64,
                step: raw.value[2] as i64,
            };
            if range.minimum > range.maximum || range.step < 0 {
                return Err(AudioDeviceError::MalformedResponse);
            }
            integer_range = Some(range);
        } else if kind == AudioControlType::Enumerated {
            let count = raw.enumerated_items();
            if count == 0 {
                return Err(AudioDeviceError::MalformedResponse);
            }
            enumerated_item_count = Some(count);
        }
        Ok(AudioControlInfo {
            id: *id,
            kind,
            value_count: raw.count as usize,
            access: raw.access,
            owner_pid: raw.owner,
            integer_range,
            enumerated_item_count,
        })
    }

    pub(super) fn control_info(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlInfo, AudioDeviceError> {
        let raw = self.query_info(id, 0)?;
        Self::info_from_raw(id, &raw)
    }

    pub(super) fn enumerated_item(
        &mut self,
        id: &AudioControlId,
        index: u32,
    ) -> Result<AudioControlEnumeratedItem, AudioDeviceError> {
        let info = self.control_info(id)?;
        Self::supported(&info)?;
        let Some(count) = info.enumerated_item_count else {
            return Err(AudioDeviceError::UnsupportedControl);
        };
        if index >= count {
            return Err(AudioDeviceError::InvalidEnumeratedItem);
        }
        let raw = self.query_info(id, index)?;
        // Drivers may clamp an invalid query to their final choice; a malformed response must
        // never relabel that choice as the requested index.
        if Self::info_from_raw(id, &raw)? != info {
            return Err(AudioDeviceError::MetadataChanged);
        }
        if raw.enumerated_item() != index {
            return Err(AudioDeviceError::MalformedResponse);
        }
        Ok(AudioControlEnumeratedItem {
            info,
            index,
            name: raw.enumerated_name(),
        })
    }

    fn supported(info: &AudioControlInfo) -> Result<(), AudioDeviceError> {
        let kinds = [
            AudioControlType::Boolean,
            AudioControlType::Integer,
            AudioControlType::Enumerated,
        ];
        if info.id.interface() != AudioControlInterface::Mixer
            || !kinds.contains(&info.kind)
            || info.value_count == 0
            || info.value_count > MAX_AUDIO_CONTROL_VALUES
        {
            return Err(AudioDeviceError::UnsupportedControl);
        }
        if info.is_inactive() {
            return Err(AudioDeviceError::InactiveControl);
        }
        Ok(())
    }

    fn validate_values(
        info: &AudioControlInfo,
        values: &AudioControlValues,
    ) -> Result<(), AudioDeviceError> {
        let valid = match (info.kind, values) {
            (AudioControlType::Boolean, AudioControlValues::Boolean(values)) => {
                values.len() == info.value_count
            }
            (AudioControlType::Integer, AudioControlValues::Integer(values)) => {
                let range = info
                    .integer_range
                    .ok_or(AudioDeviceError::MalformedResponse)?;
                let on_grid = |value: i64| {
                    range.step == 0
                        || (i128::from(value) - i128::from(range.minimum)) % i128::from(range.step)
                            == 0
                };
                values.len() == info.value_count
                    && values.iter().all(|&value| {
                        (range.minimum..=range.maximum).contains(&value) && on_grid(value)
                    })
            }
            (AudioControlType::Enumerated, AudioControlValues::Enumerated(values)) => {
                let count = info
                    .enumerated_item_count
                    .ok_or(AudioDeviceError::MalformedResponse)?;
                values.len() == info.value_count && values.iter().all(|value| *value < count)
            }
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(AudioDeviceError::InvalidValues)
        }
    }

    /// Read the element's values; expected, when given, must equal the fresh metadata.
    pub(super) fn read_control(
        &mut self,
        id: &AudioControlId,
        expected: Option<&AudioControlInfo>,
    ) -> Result<AudioControlValues, AudioDeviceError> {
        let info = self.control_info(id)?;
        if expected.is_some_and(|expected| expected != &info) {
            return Err(AudioDeviceError::MetadataChanged);
        }
        Self::supported(&info)?;
        if !info.is_readable() {
            return Err(AudioDeviceError::NotReadable);
        }
        let raw = self.read_value(id, "read control values")?;
        let slots = &raw.value[..info.value_count];
        let result = match info.kind {
            AudioControlType::Boolean => AudioControlValues::Boolean(
                slots
                    .iter()
                    .map(|value| match value {
                        0 => Ok(false),
                        1 => Ok(true),
                        _ => Err(AudioDeviceError::MalformedResponse),
                    })
                    .collect::<Result<_, _>>()?,
            ),
            AudioControlType::Integer => {
                AudioControlValues::Integer(slots.iter().map(|value| *value as i64).collect())
            }
            _ => AudioControlValues::Enumerated(
                (0..info.value_count)
                    .map(|slot| raw.enumerated_item(slot))
                    .collect(),
            ),
        };
        Self::validate_values(&info, &result).map_err(|_| AudioDeviceError::MalformedResponse)?;
        Ok(result)
    }

    fn read_value(
        &mut self,
        id: &AudioControlId,
        description: &'static str,
    ) -> Result<RawElementValue, AudioDeviceError> {
        let mut raw = RawElementValue::for_id(id.raw);
        self.ioctl(OP_ELEMENT_READ, &mut raw, description)?;
        if !raw.id.same_key(&id.raw) {
            return Err(AudioDeviceError::StaleControl);
        }
        Ok(raw)
    }

    pub(super) fn write_control(
        &mut self,
        id: &AudioControlId,
        values: &AudioControlValues,
    ) -> Result<AudioControlValues, AudioDeviceError> {
        if self.mode != AudioControlOpenMode::ReadWrite {
            return Err(AudioDeviceError::NotWritable);
        }
        let info = self.control_info(id)?;
        Self::supported(&info)?;
        if !info.is_writable() {
            return Err(AudioDeviceError::NotWritable);
        }
        if !info.is_readable() {
            return Err(AudioDeviceError::NotReadable);
        }
        Self::validate_values(&info, values)?;
        let mut raw = RawElementValue::for_id(id.raw);
        match values {
            AudioControlValues::Boolean(values) => {
                for (slot, value) in raw.value.iter_mut().zip(values) {
                    *slot = c_long::from(*value);
                }
            }
            AudioControlValues::Integer(values) => {
                for (slot, value) in raw.value.iter_mut().zip(values) {
                    *slot = *value as c_long;
                }
            }
            AudioControlValues::Enumerated(values) => {
                for (slot, value) in values.iter().enumerate() {
                    raw.set_enumerated_item(slot, *value);
                }
            }
        }
        let indeterminate = |acknowledged, source| AudioDeviceError::WriteIndeterminate {
            acknowledged,
            source: Box::new(source),
        };
        self.ioctl(OP_ELEMENT_WRITE, &mut raw, "write control values")
            .map_err(|source| indeterminate(false, source))?;
        if !raw.id.same_key(&id.raw) {
            return Err(indeterminate(true, AudioDeviceError::StaleControl));
        }
        self.read_control(id, Some(&info))
            .map_err(|source| indeterminate(true, source))
    }

    pub(super) fn change_control_lock(
        &mut self,
        id: &AudioControlId,
        action: AudioControlLockAction,
    ) -> Result<AudioControlInfo, AudioDeviceError> {
        if self.mode != AudioControlOpenMode::ReadWrite {
            return Err(AudioDeviceError::NotWritable);
        }
        let before = self.control_info(id)?;
        if id.interface() != AudioControlInterface::Mixer {
            return Err(AudioDeviceError::UnsupportedControl);
        }
        let (operation, description) = match action {
            AudioControlLockAction::Acquire => {
                Self::supported(&before)?;
                if before.access_flags() & ACCESS_WRITE == 0 {
                    return Err(AudioDeviceError::NotWritable);
                }
                (OP_ELEMENT_LOCK, "lock mixer control")
            }
            AudioControlLockAction::Release => (OP_ELEMENT_UNLOCK, "unlock mixer control"),
        };
        // The lock ABI takes one initialized element ID and no nested pointers.
        let mut raw = id.raw;
        let dispatch = driver_ioctl(
            &mut self.descriptor,
            IOC_WRITE,
            operation,
            &mut raw,
            description,
        );
        let after = self.control_info(id)?;
        match dispatch {
            // Linux unlock reports EPERM for an element this descriptor does not own.
            Err(error)
                if !(action == AudioControlLockAction::Release
                    && is_errno(&error, ERRNO_OPERATION_NOT_PERMITTED)
                    && !after.is_owned()) =>
            {
                Err(error)
            }
            _ => Ok(after),
        }
    }

    pub(super) fn set_events_subscribed(&mut self, enabled: bool) -> Result<(), AudioDeviceError> {
        let mut subscribed = c_int::from(enabled);
        self.ioctl(
            OP_SUBSCRIBE_EVENTS,
            &mut subscribed,
            "set control event subscription",
        )?;
        self.events_subscribed = enabled;
        Ok(())
    }

    pub(super) fn read_events(
        &mut self,
        limit: usize,
    ) -> Result<AudioControlEventRead, AudioDeviceError> {
        if limit == 0 || limit > MAX_AUDIO_CONTROL_EVENTS {
            return Err(AudioDeviceError::InvalidEventLimit);
        }
        if !self.events_subscribed {
            return Err(AudioDeviceError::EventsNotSubscribed);
        }
        let mut bytes = [0; EVENT_BUFFER_BYTES];
        let buffer = &mut bytes[..limit * EVENT_RECORD_BYTES];
        let read = match &mut self.descriptor {
            ControlDescriptor::Native(file) => file.read(buffer),
            ControlDescriptor::Node(node) => node.read(buffer),
        };
        let count = match read {
            Ok(0) => return Ok(AudioControlEventRead::Disconnected),
            Ok(count) => count,
            Err(error) => {
                return match error.kind() {
                    io::ErrorKind::WouldBlock => Ok(AudioControlEventRead::WouldBlock),
                    io::ErrorKind::Interrupted => Ok(AudioControlEventRead::Interrupted),
                    _ if matches!(
                        error.raw_os_error(),
                        Some(ERRNO_NO_DEVICE | ERRNO_NO_DEVICE_ADDRESS)
                    ) =>
                    {
                        Ok(AudioControlEventRead::Disconnected)
                    }
                    _ => Err(io_error("read control events", error)),
                };
            }
        };
        if count % EVENT_RECORD_BYTES != 0 || count > limit * EVENT_RECORD_BYTES {
            return Err(AudioDeviceError::MalformedResponse);
        }
        let events = bytes[..count].chunks_exact(EVENT_RECORD_BYTES);
        let events = events.map(|record| parse_event(record, self.owner));
        Ok(AudioControlEventRead::Events(
            events.collect::<Result<_, _>>()?,
        ))
    }

    /// read_events as an owned report: source, byte count, whole records with offset, type,
    /// literal mask, raw bytes and own decode result, trailing bytes and untouched errors.
    pub(super) fn read_event_report(
        &mut self,
        limit: usize,
    ) -> Result<AudioControlEventReport, AudioDeviceError> {
        if limit == 0 || limit > MAX_AUDIO_CONTROL_EVENTS {
            return Err(AudioDeviceError::InvalidEventLimit);
        }
        if !self.events_subscribed {
            return Err(AudioDeviceError::EventsNotSubscribed);
        }
        let mut bytes = [0; EVENT_BUFFER_BYTES];
        let buffer = &mut bytes[..limit * EVENT_RECORD_BYTES];
        let read = match &mut self.descriptor {
            ControlDescriptor::Native(file) => file.read(buffer),
            ControlDescriptor::Node(node) => node.read(buffer),
        };
        let outcome = match read {
            Ok(0) => AudioControlEventReadOutcome::Disconnected(None),
            Ok(count) if count > limit * EVENT_RECORD_BYTES => {
                AudioControlEventReadOutcome::Oversized {
                    reported_bytes: count,
                }
            }
            Ok(count) => {
                let whole = count / EVENT_RECORD_BYTES;
                let mut records = Vec::with_capacity(whole);
                for (index, chunk) in bytes[..whole * EVENT_RECORD_BYTES]
                    .chunks_exact(EVENT_RECORD_BYTES)
                    .enumerate()
                {
                    let mut raw = [0; EVENT_RECORD_BYTES];
                    raw.copy_from_slice(chunk);
                    records.push(AudioControlEventRecord {
                        offset: index * EVENT_RECORD_BYTES,
                        event_type: read_u32(chunk, EVENT_TYPE_OFFSET) as i32,
                        raw_mask: read_u32(chunk, EVENT_MASK_OFFSET),
                        bytes: raw,
                        decoded: parse_event(chunk, self.owner),
                    });
                }
                AudioControlEventReadOutcome::Delivered {
                    reported_bytes: count,
                    records,
                    trailing_bytes: count % EVENT_RECORD_BYTES,
                }
            }
            Err(error) => match error.kind() {
                io::ErrorKind::WouldBlock => AudioControlEventReadOutcome::WouldBlock,
                io::ErrorKind::Interrupted => AudioControlEventReadOutcome::Interrupted,
                _ if matches!(
                    error.raw_os_error(),
                    Some(ERRNO_NO_DEVICE | ERRNO_NO_DEVICE_ADDRESS)
                ) =>
                {
                    AudioControlEventReadOutcome::Disconnected(Some(error))
                }
                _ => AudioControlEventReadOutcome::Failed(error),
            },
        };
        Ok(AudioControlEventReport {
            source: self.event_source(),
            requested_records: limit,
            outcome,
        })
    }

    fn read_eld_bytes(
        &mut self,
        id: &AudioControlId,
        count: usize,
    ) -> Result<Vec<u8>, AudioDeviceError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let raw = self.read_value(id, "read PCM ELD bytes")?;
        let bytes = raw.value.iter().flat_map(|word| word.to_ne_bytes());
        Ok(bytes.take(count).collect())
    }

    fn read_receiver_jack(
        &mut self,
        id: &AudioControlId,
    ) -> Result<(AudioControlInfo, bool), AudioDeviceError> {
        let info = self.control_info(id)?;
        if info.kind != AudioControlType::Boolean || info.value_count != 1 {
            return Err(AudioDeviceError::UnsupportedControl);
        }
        validate_readable(&info)?;
        let raw = self.read_value(id, "read receiver jack presence")?;
        match raw.value[0] {
            0 => Ok((info, false)),
            1 => Ok((info, true)),
            _ => Err(AudioDeviceError::MalformedResponse),
        }
    }

    pub(super) fn read_pcm_eld(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
    ) -> Result<AudioControlEldObservation, AudioDeviceError> {
        // Linux v6.12 patch_hdmi.c binds the PCM-interface ELD Bytes control by device number;
        // generic HDA HDMI has one playback substream and names its jack with the same PCM number.
        let info = self.control_info(id)?;
        validate_eld_association(self.card.card_index, &info, association)?;
        let name = match association.endpoint.device_index {
            0 => "HDMI/DP Jack".to_owned(),
            device => format!("HDMI/DP,pcm={device} Jack"),
        };
        let mut jack = None;
        for candidate in self.list_controls()? {
            if candidate.interface() == AudioControlInterface::Card
                && candidate.name_bytes() == name.as_bytes()
                && candidate.device() == 0
                && candidate.subdevice() == 0
                && candidate.index() == 0
                && jack.replace(candidate).is_some()
            {
                return Err(AudioDeviceError::AmbiguousReceiverControl);
            }
        }
        let jack = jack.map(|id| self.read_receiver_jack(&id)).transpose()?;
        let bytes = self.read_eld_bytes(id, info.value_count)?;
        let source = self.event_source();
        Ok(AudioControlEldObservation {
            info,
            association,
            source,
            bytes,
            jack,
        })
    }

    pub(super) fn read_jack(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlJackObservation, AudioDeviceError> {
        if id.interface() != AudioControlInterface::Card || !id.name_bytes().ends_with(b" Jack") {
            return Err(AudioDeviceError::UnsupportedControl);
        }
        let (info, present) = self.read_receiver_jack(id)?;
        Ok(AudioControlJackObservation {
            info,
            source: self.event_source(),
            present,
        })
    }

    pub(super) fn read_control_tlv(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlTlv, AudioDeviceError> {
        let info = self.control_info(id)?;
        Self::supported(&info)?;
        if info.kind != AudioControlType::Integer {
            return Err(AudioDeviceError::UnsupportedControl);
        }
        validate_readable(&info)?;
        if !info.is_tlv_readable() {
            return Err(AudioDeviceError::TlvNotReadable);
        }
        self.read_tlv(id, info)
    }

    pub(super) fn read_channel_map_tlv(
        &mut self,
        id: &AudioControlId,
    ) -> Result<AudioControlTlv, AudioDeviceError> {
        let info = self.control_info(id)?;
        validate_channel_map_info(&info)?;
        self.read_tlv(id, info)
    }

    pub(super) fn read_channel_map(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
    ) -> Result<AudioControlCurrentChannelMap, AudioDeviceError> {
        let info = self.control_info(id)?;
        validate_channel_map_association(self.card.card_index, &info, association)?;
        // PCM map values use the native signed-long Integer union, not the Enumerated variant.
        // Flags above bit sixteen are part of each position, so no gain range check applies.
        let raw = self.read_value(id, "read current PCM channel map")?;
        let positions = raw.value[..info.value_count]
            .iter()
            .map(|value| u32::try_from(*value).map(AudioChannelMapPosition::from_raw))
            .collect::<Result<_, _>>()
            .map_err(|_| AudioDeviceError::MalformedResponse)?;
        Ok(AudioControlCurrentChannelMap {
            info,
            association,
            positions,
        })
    }

    pub(super) fn write_pcm_channel_map<E: From<AudioDeviceError>>(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
        positions: &[AudioChannelMapPosition],
        before_write: impl FnOnce() -> Result<(), E>,
    ) -> Result<AudioControlCurrentChannelMap, E> {
        if self.mode != AudioControlOpenMode::ReadWrite {
            return Err(AudioDeviceError::NotWritable.into());
        }
        let before = self.read_channel_map(id, association)?;
        let value_count = before.info.value_count;
        if !before.info.is_writable() {
            return Err(AudioDeviceError::NotWritable.into());
        }
        if positions.is_empty() || positions.len() > value_count {
            let channels = positions.len();
            return Err(AudioDeviceError::ChannelMapCapacityMismatch {
                channels,
                value_count,
            }
            .into());
        }
        // Channel-map values use signed-long slots, so every u32 position word fits LP64 c_long.
        // Remaining slots stay zero (UNKNOWN).
        let mut raw = RawElementValue::for_id(id.raw);
        for (slot, position) in raw.value.iter_mut().zip(positions) {
            *slot = position.raw() as c_long;
        }
        before_write()?;
        self.ioctl(OP_ELEMENT_WRITE, &mut raw, "write prepared PCM channel map")?;
        if !raw.id.same_key(&id.raw) {
            return Err(AudioDeviceError::StaleControl.into());
        }
        let after = self.read_channel_map(id, association)?;
        if after.info != before.info {
            return Err(AudioDeviceError::MetadataChanged.into());
        }
        Ok(after)
    }

    /// write_pcm_channel_map keeping each step (map before, flags, readback even after a failed
    /// write, first and secondary errors); at most one write is dispatched.
    pub(super) fn write_pcm_channel_map_history<E: From<AudioDeviceError>>(
        &mut self,
        id: &AudioControlId,
        association: AudioControlPcmAssociation,
        positions: &[AudioChannelMapPosition],
        before_write: impl FnOnce() -> Result<(), E>,
    ) -> AudioControlChannelMapWriteHistory<E> {
        let mut history = AudioControlChannelMapWriteHistory {
            before: None,
            attempted: false,
            acknowledged: false,
            after: None,
            primary: None,
            secondary: None,
        };
        if self.mode != AudioControlOpenMode::ReadWrite {
            history.primary = Some(AudioDeviceError::NotWritable.into());
            return history;
        }
        let before = match self.read_channel_map(id, association) {
            Ok(before) => before,
            Err(error) => {
                history.primary = Some(error.into());
                return history;
            }
        };
        let value_count = before.info.value_count;
        let writable = before.info.is_writable();
        let before_info = before.info.clone();
        history.before = Some(before);
        if !writable {
            history.primary = Some(AudioDeviceError::NotWritable.into());
            return history;
        }
        if positions.is_empty() || positions.len() > value_count {
            history.primary = Some(
                AudioDeviceError::ChannelMapCapacityMismatch {
                    channels: positions.len(),
                    value_count,
                }
                .into(),
            );
            return history;
        }
        let mut raw = RawElementValue::for_id(id.raw);
        for (slot, position) in raw.value.iter_mut().zip(positions) {
            *slot = position.raw() as c_long;
        }
        if let Err(error) = before_write() {
            history.primary = Some(error);
            return history;
        }
        history.attempted = true;
        let written = self.ioctl(OP_ELEMENT_WRITE, &mut raw, "write prepared PCM channel map");
        history.acknowledged = written.is_ok();
        let write_error = match written {
            Ok(_) if !raw.id.same_key(&id.raw) => Some(AudioDeviceError::StaleControl),
            Ok(_) => None,
            Err(error) => Some(error),
        };
        let readback = self.read_channel_map(id, association);
        match (write_error, readback) {
            (Some(primary), Ok(after)) => {
                history.primary = Some(primary.into());
                history.after = Some(after);
            }
            (Some(primary), Err(secondary)) => {
                history.primary = Some(primary.into());
                history.secondary = Some(secondary);
            }
            (None, Ok(after)) => {
                if after.info != before_info {
                    history.primary = Some(AudioDeviceError::MetadataChanged.into());
                }
                history.after = Some(after);
            }
            (None, Err(error)) => history.primary = Some(error.into()),
        }
        history
    }

    // Each public path validates its own interface/type/count before using this transport.
    fn read_tlv(
        &mut self,
        id: &AudioControlId,
        info: AudioControlInfo,
    ) -> Result<AudioControlTlv, AudioDeviceError> {
        let mut raw = RawControlTlv::for_id(id.numid());
        driver_tlv_read(&mut self.descriptor, &mut raw)?;
        let length = raw.length as usize;
        if raw.numid != id.numid() || length > MAX_AUDIO_CONTROL_TLV_BYTES {
            return Err(AudioDeviceError::MalformedResponse);
        }
        let total_words = (raw.words[1] as usize).div_ceil(TLV_WORD_BYTES) + TLV_HEADER_WORDS;
        if total_words > TLV_STORAGE_WORDS {
            return Err(AudioDeviceError::TlvTooLarge);
        }
        if length < TLV_IOCTL_HEADER_BYTES || total_words * TLV_WORD_BYTES > length {
            return Err(AudioDeviceError::InvalidTlv);
        }
        Ok(AudioControlTlv {
            info,
            words: raw.words[..total_words].to_vec(),
        })
    }
}

fn pcm_stream(direction: AudioPcmDirection) -> i32 {
    match direction {
        AudioPcmDirection::Playback => PCM_STREAM_PLAYBACK,
        AudioPcmDirection::Capture => PCM_STREAM_CAPTURE,
    }
}

// Linux x86-64 socket constants and ucred layout follow Linux v6.12 UAPI and
// man7.org/linux/man-pages/man7/unix.7.html. No descriptors cross this boundary.
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
unsafe extern "C" {
    fn getsockopt(
        socket: c_int,
        level: c_int,
        option: c_int,
        value: *mut std::ffi::c_void,
        length: *mut u32,
    ) -> c_int;
    fn geteuid() -> u32;
}

pub(super) fn effective_user_id() -> io::Result<u32> {
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        // SAFETY: geteuid takes no pointers and returns the calling process's
        // effective uid_t, independently represented as u32 on this supported ABI.
        Ok(unsafe { geteuid() })
    }
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "audio peer credentials ABI",
        ))
    }
}

#[cfg(unix)]
pub(super) fn unix_peer_credentials(
    stream: &std::os::unix::net::UnixStream,
) -> io::Result<AudioPeerCredentials> {
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        const SOCKET_LEVEL: c_int = 1;
        const PEER_CREDENTIALS: c_int = 17;
        #[repr(C)]
        struct PeerIdentity {
            pid: i32,
            uid: u32,
            gid: u32,
        }

        let mut identity = PeerIdentity {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut length = std::mem::size_of::<PeerIdentity>() as u32;
        // SAFETY: the borrowed stream owns a live descriptor for this synchronous call; initialized
        // ucred storage and socklen_t stay valid and unaliased; getsockopt writes at most that.
        let result = unsafe {
            getsockopt(
                stream.as_raw_fd(),
                SOCKET_LEVEL,
                PEER_CREDENTIALS,
                (&mut identity as *mut PeerIdentity).cast(),
                &mut length,
            )
        };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
        if length as usize != std::mem::size_of::<PeerIdentity>() || identity.pid <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Unix peer credentials",
            ));
        }
        Ok(AudioPeerCredentials {
            process_id: identity.pid as u32,
            user_id: identity.uid,
            group_id: identity.gid,
        })
    }
    #[cfg(not(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )))]
    {
        let _ = stream;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "audio peer credentials ABI",
        ))
    }
}

// Linux x86-64 LP64 netlink records (v6.12 kobject_uevent.c, af_netlink.c). Sender address and
// credentials are kernel metadata; only port zero with zero credentials is trusted as a uevent.
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
mod kernel_event_abi {
    use std::ffi::{c_int, c_void};

    pub(super) const ADDRESS_NETLINK: c_int = 16;
    pub(super) const SOCKET_DATAGRAM: c_int = 2;
    pub(super) const SOCKET_NONBLOCK: c_int = 0o4000;
    pub(super) const SOCKET_CLOEXEC: c_int = 0o2000000;
    pub(super) const KOBJECT_UEVENT: c_int = 15;
    pub(super) const KERNEL_GROUP: u32 = 1;
    pub(super) const SOCKET_LEVEL: c_int = 1;
    pub(super) const PASS_CREDENTIALS: c_int = 16;
    pub(super) const SCM_CREDENTIALS: c_int = 2;
    pub(super) const MESSAGE_CONTROL_TRUNCATED: c_int = 0x08;
    pub(super) const MESSAGE_TRUNCATED: c_int = 0x20;
    pub(super) const MESSAGE_DONTWAIT: c_int = 0x40;
    pub(super) const CREDENTIAL_CONTROL_WORDS: usize = 4;
    pub(super) const CREDENTIAL_PID_OFFSET: usize = 16;
    pub(super) const CREDENTIAL_UID_OFFSET: usize = 20;
    pub(super) const CREDENTIAL_GID_OFFSET: usize = 24;
    pub(super) const CREDENTIAL_RECORD_BYTES: usize = 28;

    #[repr(C)]
    pub(super) struct Address {
        pub(super) family: u16,
        pub(super) padding: u16,
        pub(super) port: u32,
        pub(super) groups: u32,
    }

    #[repr(C)]
    pub(super) struct Vector {
        pub(super) base: *mut c_void,
        pub(super) length: usize,
    }

    #[repr(C)]
    pub(super) struct Message {
        pub(super) address: *mut Address,
        pub(super) address_bytes: u32,
        pub(super) address_padding: u32,
        pub(super) vectors: *mut Vector,
        pub(super) vector_count: usize,
        pub(super) control: *mut c_void,
        pub(super) control_bytes: usize,
        pub(super) flags: c_int,
        pub(super) tail_padding: u32,
    }

    const _: () = {
        assert!(std::mem::size_of::<Address>() == 12);
        assert!(std::mem::size_of::<Vector>() == 16);
        assert!(std::mem::size_of::<Message>() == 56);
        assert!(std::mem::offset_of!(Message, vectors) == 16);
        assert!(std::mem::offset_of!(Message, control) == 32);
        assert!(std::mem::offset_of!(Message, flags) == 48);
    };

    unsafe extern "C" {
        pub(super) fn socket(domain: c_int, kind: c_int, protocol: c_int) -> c_int;

        pub(super) fn bind(socket: c_int, address: *const Address, length: u32) -> c_int;

        pub(super) fn setsockopt(
            socket: c_int,
            level: c_int,
            option: c_int,
            value: *const c_void,
            length: u32,
        ) -> c_int;

        pub(super) fn recvmsg(socket: c_int, message: *mut c_void, flags: c_int) -> isize;
    }
}

pub(super) struct KernelEventSocket {
    file: File,
}

impl KernelEventSocket {
    pub(super) fn open() -> io::Result<Self> {
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            use kernel_event_abi::*;
            use std::os::fd::FromRawFd;
            // SAFETY: socket takes integer constants only. A nonnegative result
            // becomes one File owner immediately, including all later failures.
            let descriptor = unsafe {
                socket(
                    ADDRESS_NETLINK,
                    SOCKET_DATAGRAM | SOCKET_NONBLOCK | SOCKET_CLOEXEC,
                    KOBJECT_UEVENT,
                )
            };
            if descriptor < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: The freshly returned descriptor has no other Rust owner.
            let file = unsafe { File::from_raw_fd(descriptor) };
            let enabled: c_int = 1;
            // SAFETY: Live initialized c_int and exact socklen_t remain stationary
            // for the synchronous call; setsockopt retains neither pointer.
            if unsafe {
                setsockopt(
                    file.as_raw_fd(),
                    SOCKET_LEVEL,
                    PASS_CREDENTIALS,
                    (&enabled as *const c_int).cast(),
                    std::mem::size_of::<c_int>() as u32,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            let address = Address {
                family: ADDRESS_NETLINK as u16,
                padding: 0,
                port: 0,
                groups: KERNEL_GROUP,
            };
            // SAFETY: the initialized sockaddr_nl has the verified native size; bind borrows it
            // synchronously and picks a unique port; only the uevent multicast group is joined.
            if unsafe {
                bind(
                    file.as_raw_fd(),
                    &address,
                    std::mem::size_of::<Address>() as u32,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { file })
        }
        #[cfg(not(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux x86-64 uevent ABI required",
            ))
        }
    }

    pub(super) fn receive(&mut self) -> io::Result<Option<AudioKernelEventDatagram>> {
        #[cfg(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        ))]
        {
            use kernel_event_abi::*;
            let mut packet = AudioKernelEventDatagram {
                bytes: [0; AUDIO_KERNEL_EVENT_BYTES],
                length: 0,
                authenticated: false,
                truncated: false,
            };
            let mut address = Address {
                family: 0,
                padding: 0,
                port: 0,
                groups: 0,
            };
            let mut ancillary = [0u64; CREDENTIAL_CONTROL_WORDS];
            let mut vector = Vector {
                base: packet.bytes.as_mut_ptr().cast(),
                length: packet.bytes.len(),
            };
            let mut message = Message {
                address: &mut address,
                address_bytes: std::mem::size_of::<Address>() as u32,
                address_padding: 0,
                vectors: &mut vector,
                vector_count: 1,
                control: ancillary.as_mut_ptr().cast(),
                control_bytes: std::mem::size_of_val(&ancillary),
                flags: 0,
                tail_padding: 0,
            };
            // SAFETY: all repr(C) records and payload/ancillary bytes are initialized and
            // exclusively live; one iovec covers the bounded array; no rights are requested.
            let count = unsafe {
                recvmsg(
                    self.file.as_raw_fd(),
                    (&mut message as *mut Message).cast(),
                    MESSAGE_DONTWAIT,
                )
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                return if error.kind() == io::ErrorKind::WouldBlock {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
            let count = usize::try_from(count).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "negative uevent datagram extent",
                )
            })?;
            packet.length = count.min(packet.bytes.len());
            packet.truncated = count > packet.bytes.len()
                || message.flags & (MESSAGE_TRUNCATED | MESSAGE_CONTROL_TRUNCATED) != 0
                || message.control_bytes > std::mem::size_of_val(&ancillary);
            let mut credentials = [0u8; std::mem::size_of::<[u64; CREDENTIAL_CONTROL_WORDS]>()];
            for (target, word) in credentials
                .chunks_exact_mut(std::mem::size_of::<u64>())
                .zip(ancillary)
            {
                target.copy_from_slice(&word.to_ne_bytes());
            }
            let control_length = u64::from_ne_bytes(
                credentials[..std::mem::size_of::<u64>()]
                    .try_into()
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "uevent control header")
                    })?,
            );
            let level = read_u32(&credentials, std::mem::size_of::<u64>()) as c_int;
            let kind = read_u32(
                &credentials,
                std::mem::size_of::<u64>() + std::mem::size_of::<c_int>(),
            ) as c_int;
            packet.authenticated = !packet.truncated
                && message.address_bytes as usize == std::mem::size_of::<Address>()
                && address.family == ADDRESS_NETLINK as u16
                && address.port == 0
                && address.groups == KERNEL_GROUP
                && message.control_bytes >= CREDENTIAL_RECORD_BYTES
                && control_length == CREDENTIAL_RECORD_BYTES as u64
                && level == SOCKET_LEVEL
                && kind == SCM_CREDENTIALS
                && read_u32(&credentials, CREDENTIAL_PID_OFFSET) == 0
                && read_u32(&credentials, CREDENTIAL_UID_OFFSET) == 0
                && read_u32(&credentials, CREDENTIAL_GID_OFFSET) == 0;
            Ok(Some(packet))
        }
        #[cfg(not(all(
            target_os = "linux",
            target_arch = "x86_64",
            target_pointer_width = "64"
        )))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Linux x86-64 uevent ABI required",
            ))
        }
    }
}
