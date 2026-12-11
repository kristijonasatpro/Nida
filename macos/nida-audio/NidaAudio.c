// Nida Audio — a loopback sound device for macOS.
//
// What a program plays on "Nida Audio" comes out of the device's own input, so
// another program takes it as its microphone: a bus of Nida that "Plays on"
// Nida Audio is heard by a browser, Zoom or Teams as a microphone.
//
// It is an AudioServerPlugIn (<CoreAudio/AudioServerPlugIn.h>): a bundle in
// /Library/Audio/Plug-Ins/HAL that the Mac's sound server loads when it
// starts. It talks to nothing and reads no file; all it has is a ring of
// samples for each device, and the Mac's own clock.
//
// The devices (DEVICES of them, each on its own):
//   - two channels in, two out, 32-bit float, 48 kHz and nothing else — the
//     rate Nida mixes at, so nothing is resampled on the way in;
//   - no volume and no mute: what is played is what is heard, sample for
//     sample, one buffer of the listener's later;
//   - offered as the Mac's default INPUT (a browser follows that), never as
//     its default OUTPUT, so the Mac's own sound is not sent into it by a
//     slip in System Settings.
//
// Every property is answered by ONE routine (`property`), asked either for a
// size or for the data, so the three questions the sound server puts — is it
// there, how big, what is it — cannot disagree.

#include <CoreAudio/AudioServerPlugIn.h>
#include <mach/mach_time.h>
#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <string.h>

// ---------------------------------------------------------------- the shape

#define DEVICES 2
#define CHANNELS 2
#define RATE 48000.0
// Samples kept for each device, in frames: a power of two (1.4 s). A listener
// reads what was played one of its own buffers ago, far inside this.
#define RING_FRAMES 65536
// How often the clock gives the sound server a time to hold on to.
#define PERIOD_FRAMES 16384

// The plug-in is object 1 (kAudioObjectPlugInObject). Device n (from 0) is
// object 2 + 3n, its input stream the next, its output stream the one after.
#define FIRST_DEVICE 2
#define OBJECTS_A_DEVICE 3

typedef enum { NOTHING, PLUGIN, DEVICE, STREAM_IN, STREAM_OUT } Kind;

static Kind kind_of(AudioObjectID object, UInt32* device) {
    if (object == kAudioObjectPlugInObject) {
        return PLUGIN;
    }
    if (object < FIRST_DEVICE || object >= FIRST_DEVICE + OBJECTS_A_DEVICE * DEVICES) {
        return NOTHING;
    }
    *device = (object - FIRST_DEVICE) / OBJECTS_A_DEVICE;
    switch ((object - FIRST_DEVICE) % OBJECTS_A_DEVICE) {
        case 0: return DEVICE;
        case 1: return STREAM_IN;
        default: return STREAM_OUT;
    }
}

static AudioObjectID device_id(UInt32 device) { return FIRST_DEVICE + OBJECTS_A_DEVICE * device; }
static AudioObjectID input_id(UInt32 device) { return device_id(device) + 1; }
static AudioObjectID output_id(UInt32 device) { return device_id(device) + 2; }

static CFStringRef device_name(UInt32 device) {
    return device == 0 ? CFSTR("Nida Audio") : CFSTR("Nida Audio 2");
}
static CFStringRef device_uid(UInt32 device) {
    return device == 0 ? CFSTR("lt.proconf.nida.audio.1") : CFSTR("lt.proconf.nida.audio.2");
}
#define MODEL_UID CFSTR("lt.proconf.nida.audio")
#define MAKER CFSTR("Nida")

// ---------------------------------------------------------------- the state

typedef struct {
    // Starting and stopping (not on the sound thread).
    pthread_mutex_t lock;
    UInt32 running; // how many clients have started it

    // Set when the first client starts it, read by the sound thread: the
    // Mac's clock at sample 0. It is the ONE word a start publishes — later
    // at every start than at the one before — so it is also the clock's seed
    // and what tells the ring a new run of time has begun: nobody can read
    // the start's time of one start and the seed of another.
    _Atomic UInt64 anchor;
    // The sound server has marked a sample time of this direction as valid
    // (0 what is heard, 1 what is played): from then on a time of that
    // direction not so marked is no time. (Until it has, the mark is not
    // gone by: a server that never sets it would leave the device silent
    // for good.)
    _Atomic Boolean marks_seen[2];

    // The sound thread's own: the sound server reads and writes a device on
    // one thread, one call after the other. Atomic so that no call here ever
    // waits; were two calls for one device ever to overlap, samples could be
    // heard torn — this is not made safe for that.
    _Atomic UInt64 anchor_seen;
    _Atomic SInt64 from; // the ring holds what was played in [from, upto)
    _Atomic SInt64 upto;
    Float32 ring[RING_FRAMES * CHANNELS];
} Device;

static Device devices[DEVICES];
static Float64 ticks_a_frame; // the Mac's clock ticks in one sample
static pthread_once_t once = PTHREAD_ONCE_INIT;
static _Atomic UInt32 references;

static void set_up(void) {
    mach_timebase_info_data_t base;
    mach_timebase_info(&base);
    ticks_a_frame = (1e9 * (Float64)base.denom / (Float64)base.numer) / RATE;
    for (UInt32 n = 0; n < DEVICES; n++) {
        pthread_mutex_init(&devices[n].lock, NULL);
    }
}

// ---------------------------------------------------------------- the ring

// A time stamp's sample time as a whole sample: the nearest, the same way on
// both sides of zero. False for a time that is no time: not a number, beyond
// counting, or not marked valid by a sound server that marks its times.
static Boolean whole(Device* device, int direction, const AudioTimeStamp* stamp, SInt64* out) {
    if ((stamp->mFlags & kAudioTimeStampSampleTimeValid) != 0) {
        atomic_store_explicit(&device->marks_seen[direction], true, memory_order_relaxed);
    } else if (atomic_load_explicit(&device->marks_seen[direction], memory_order_relaxed)) {
        return false;
    }
    Float64 sample_time = stamp->mSampleTime;
    if (!(sample_time > -9.0e15 && sample_time < 9.0e15)) {
        return false;
    }
    *out = (SInt64)floor(sample_time + 0.5);
    return true;
}

// A new start is a new run of sample times: nothing of the last one is heard.
static void new_start_empties(Device* device) {
    UInt64 start = atomic_load_explicit(&device->anchor, memory_order_acquire);
    if (start != atomic_load_explicit(&device->anchor_seen, memory_order_relaxed)) {
        atomic_store_explicit(&device->anchor_seen, start, memory_order_relaxed);
        atomic_store_explicit(&device->from, 0, memory_order_relaxed);
        atomic_store_explicit(&device->upto, 0, memory_order_relaxed);
    }
}

static void copy_in(Device* device, SInt64 at, const Float32* played, UInt32 frames) {
    UInt32 first = (UInt32)((UInt64)at & (RING_FRAMES - 1));
    UInt32 before_the_end = RING_FRAMES - first;
    if (before_the_end > frames) {
        before_the_end = frames;
    }
    memcpy(&device->ring[first * CHANNELS], played, before_the_end * CHANNELS * sizeof(Float32));
    memcpy(&device->ring[0], played + before_the_end * CHANNELS,
           (frames - before_the_end) * CHANNELS * sizeof(Float32));
}

static void copy_out(const Device* device, SInt64 at, Float32* heard, UInt32 frames) {
    UInt32 first = (UInt32)((UInt64)at & (RING_FRAMES - 1));
    UInt32 before_the_end = RING_FRAMES - first;
    if (before_the_end > frames) {
        before_the_end = frames;
    }
    memcpy(heard, &device->ring[first * CHANNELS], before_the_end * CHANNELS * sizeof(Float32));
    memcpy(heard + before_the_end * CHANNELS, &device->ring[0],
           (frames - before_the_end) * CHANNELS * sizeof(Float32));
}

static void silence_in(Device* device, SInt64 at, UInt32 frames) {
    UInt32 first = (UInt32)((UInt64)at & (RING_FRAMES - 1));
    UInt32 before_the_end = RING_FRAMES - first;
    if (before_the_end > frames) {
        before_the_end = frames;
    }
    memset(&device->ring[first * CHANNELS], 0, (size_t)before_the_end * CHANNELS * sizeof(Float32));
    memset(&device->ring[0], 0, (size_t)(frames - before_the_end) * CHANNELS * sizeof(Float32));
}

// What is played from sample `at` on. The ring holds one unbroken run of
// time, [from, upto):
//   - played on from where the last ended: the run grows;
//   - a gap (a cycle the sound server skipped): the gap is silence, and what
//     was played before it is still there for a listener that is behind;
//   - time gone BACK, or a gap longer than the ring: nothing held belongs to
//     this run of time — it is dropped, all of it, rather than heard again.
static void played(Device* device, SInt64 at, const Float32* samples, UInt32 frames) {
    if (frames > RING_FRAMES) { // more than the ring holds: its end is what is kept
        samples += (size_t)(frames - RING_FRAMES) * CHANNELS;
        at += (SInt64)(frames - RING_FRAMES);
        frames = RING_FRAMES;
    }
    SInt64 from = atomic_load_explicit(&device->from, memory_order_relaxed);
    SInt64 upto = atomic_load_explicit(&device->upto, memory_order_relaxed);
    if (at < upto || at - upto >= RING_FRAMES) {
        from = at;
    } else if (at > upto) {
        silence_in(device, upto, (UInt32)(at - upto));
    }
    copy_in(device, at, samples, frames);
    upto = at + frames;
    if (upto - from > RING_FRAMES) {
        from = upto - RING_FRAMES;
    }
    atomic_store_explicit(&device->from, from, memory_order_relaxed);
    atomic_store_explicit(&device->upto, upto, memory_order_relaxed);
}

// What is heard from sample `at` on: what was played then, silence where
// nothing was (nobody playing, or no longer held).
static void heard(Device* device, SInt64 at, Float32* samples, UInt32 frames) {
    memset(samples, 0, (size_t)frames * CHANNELS * sizeof(Float32));
    SInt64 from = atomic_load_explicit(&device->from, memory_order_relaxed);
    SInt64 upto = atomic_load_explicit(&device->upto, memory_order_relaxed);
    if (upto - from > RING_FRAMES) {
        from = upto - RING_FRAMES;
    }
    SInt64 first = at > from ? at : from;
    SInt64 end = at + (SInt64)frames < upto ? at + (SInt64)frames : upto;
    if (first < end) {
        copy_out(device, first, samples + (first - at) * CHANNELS, (UInt32)(end - first));
    }
}

// ---------------------------------------------------------------- properties

static AudioStreamBasicDescription the_format(void) {
    AudioStreamBasicDescription format = {0};
    format.mSampleRate = RATE;
    format.mFormatID = kAudioFormatLinearPCM;
    format.mFormatFlags =
        kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian | kAudioFormatFlagIsPacked;
    format.mBytesPerPacket = CHANNELS * sizeof(Float32);
    format.mFramesPerPacket = 1;
    format.mBytesPerFrame = CHANNELS * sizeof(Float32);
    format.mChannelsPerFrame = CHANNELS;
    format.mBitsPerChannel = 8 * sizeof(Float32);
    return format;
}

static Boolean is_the_format(const AudioStreamBasicDescription* asked) {
    AudioStreamBasicDescription format = the_format();
    return asked->mSampleRate == format.mSampleRate && asked->mFormatID == format.mFormatID &&
           asked->mFormatFlags == format.mFormatFlags &&
           asked->mBytesPerPacket == format.mBytesPerPacket &&
           asked->mFramesPerPacket == format.mFramesPerPacket &&
           asked->mBytesPerFrame == format.mBytesPerFrame &&
           asked->mChannelsPerFrame == format.mChannelsPerFrame &&
           asked->mBitsPerChannel == format.mBitsPerChannel;
}

// One value of a fixed size: all of it or an error.
static OSStatus one(const void* value, UInt32 bytes, UInt32 room, void* out, UInt32* size) {
    *size = bytes;
    if (out != NULL) {
        if (room < bytes) {
            return kAudioHardwareBadPropertySizeError;
        }
        memcpy(out, value, bytes);
    }
    return kAudioHardwareNoError;
}

// A list: as many whole items as there is room for.
static OSStatus list(const void* items, UInt32 item, UInt32 count, UInt32 room, void* out,
                     UInt32* size) {
    if (out == NULL) {
        *size = item * count;
        return kAudioHardwareNoError;
    }
    UInt32 fit = room / item;
    if (fit > count) {
        fit = count;
    }
    if (fit > 0) {
        memcpy(out, items, (size_t)fit * item);
    }
    *size = fit * item;
    return kAudioHardwareNoError;
}

// A string: the asker owns the one it is given.
static OSStatus string(CFStringRef value, UInt32 room, void* out, UInt32* size) {
    *size = sizeof(CFStringRef);
    if (out != NULL) {
        if (room < sizeof(CFStringRef)) {
            return kAudioHardwareBadPropertySizeError;
        }
        CFRetain(value);
        memcpy(out, &value, sizeof(CFStringRef));
    }
    return kAudioHardwareNoError;
}

#define ONE(type, value)                                  \
    do {                                                  \
        type the_value = (value);                         \
        return one(&the_value, sizeof(type), room, out, size); \
    } while (0)

// Of `objects` (each of class `class`, an AudioObject besides), those a
// qualifier of classes asks for — all of them when it names none.
static OSStatus owned(const AudioObjectID* objects, UInt32 count, AudioClassID class,
                      UInt32 qualifier_bytes, const void* qualifier, UInt32 room, void* out,
                      UInt32* size) {
    UInt32 classes = qualifier == NULL ? 0 : qualifier_bytes / sizeof(AudioClassID);
    Boolean asked = classes == 0;
    for (UInt32 n = 0; n < classes; n++) {
        AudioClassID wanted;
        memcpy(&wanted, (const UInt8*)qualifier + n * sizeof(AudioClassID), sizeof(AudioClassID));
        if (wanted == class || wanted == kAudioObjectClassID) {
            asked = true;
        }
    }
    return list(objects, sizeof(AudioObjectID), asked ? count : 0, room, out, size);
}

static OSStatus plugin_property(const AudioObjectPropertyAddress* address, UInt32 qualifier_bytes,
                                const void* qualifier, UInt32 room, void* out, UInt32* size) {
    AudioObjectID all[DEVICES];
    for (UInt32 n = 0; n < DEVICES; n++) {
        all[n] = device_id(n);
    }
    switch (address->mSelector) {
        case kAudioObjectPropertyBaseClass: ONE(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass: ONE(AudioClassID, kAudioPlugInClassID);
        case kAudioObjectPropertyOwner: ONE(AudioObjectID, kAudioObjectUnknown);
        case kAudioObjectPropertyManufacturer: return string(MAKER, room, out, size);
        case kAudioObjectPropertyOwnedObjects:
            return owned(all, DEVICES, kAudioDeviceClassID, qualifier_bytes, qualifier, room, out,
                         size);
        case kAudioPlugInPropertyDeviceList:
            return list(all, sizeof(AudioObjectID), DEVICES, room, out, size);
        case kAudioPlugInPropertyTranslateUIDToDevice: {
            AudioObjectID found = kAudioObjectUnknown;
            if (out != NULL) {
                if (qualifier == NULL || qualifier_bytes != sizeof(CFStringRef)) {
                    return kAudioHardwareBadPropertySizeError;
                }
                CFStringRef uid;
                memcpy(&uid, qualifier, sizeof(CFStringRef));
                for (UInt32 n = 0; uid != NULL && n < DEVICES; n++) {
                    if (CFStringCompare(uid, device_uid(n), 0) == kCFCompareEqualTo) {
                        found = device_id(n);
                    }
                }
            }
            ONE(AudioObjectID, found);
        }
        case kAudioPlugInPropertyResourceBundle: return string(CFSTR(""), room, out, size);
        default: return kAudioHardwareUnknownPropertyError;
    }
}

static OSStatus device_property(UInt32 device, const AudioObjectPropertyAddress* address,
                                UInt32 qualifier_bytes, const void* qualifier, UInt32 room,
                                void* out, UInt32* size) {
    AudioObjectID self = device_id(device);
    Boolean input = address->mScope == kAudioObjectPropertyScopeInput;
    Boolean output = address->mScope == kAudioObjectPropertyScopeOutput;
    // The streams of the scope asked: input, output, or both.
    AudioObjectID streams[2];
    UInt32 stream_count = 0;
    if (!output) {
        streams[stream_count++] = input_id(device);
    }
    if (!input) {
        streams[stream_count++] = output_id(device);
    }
    switch (address->mSelector) {
        case kAudioObjectPropertyBaseClass: ONE(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass: ONE(AudioClassID, kAudioDeviceClassID);
        case kAudioObjectPropertyOwner: ONE(AudioObjectID, kAudioObjectPlugInObject);
        case kAudioObjectPropertyName: return string(device_name(device), room, out, size);
        case kAudioObjectPropertyManufacturer: return string(MAKER, room, out, size);
        case kAudioObjectPropertyOwnedObjects:
            return owned(streams, stream_count, kAudioStreamClassID, qualifier_bytes, qualifier,
                         room, out, size);
        case kAudioObjectPropertyControlList:
            return list(streams, sizeof(AudioObjectID), 0, room, out, size); // no controls
        case kAudioDevicePropertyDeviceUID: return string(device_uid(device), room, out, size);
        case kAudioDevicePropertyModelUID: return string(MODEL_UID, room, out, size);
        case kAudioDevicePropertyTransportType: ONE(UInt32, kAudioDeviceTransportTypeVirtual);
        case kAudioDevicePropertyRelatedDevices:
            return list(&self, sizeof(AudioObjectID), 1, room, out, size);
        case kAudioDevicePropertyClockDomain: ONE(UInt32, 0);
        case kAudioDevicePropertyDeviceIsAlive: ONE(UInt32, 1);
        case kAudioDevicePropertyDeviceIsRunning: {
            UInt32 running = 0;
            if (out != NULL) {
                pthread_mutex_lock(&devices[device].lock);
                running = devices[device].running > 0 ? 1 : 0;
                pthread_mutex_unlock(&devices[device].lock);
            }
            ONE(UInt32, running);
        }
        // A microphone for the Mac to follow; never where the Mac's own
        // sound goes, nor its alert sounds.
        case kAudioDevicePropertyDeviceCanBeDefaultDevice: ONE(UInt32, input ? 1 : 0);
        case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice: ONE(UInt32, 0);
        case kAudioDevicePropertyLatency: ONE(UInt32, 0);
        case kAudioDevicePropertySafetyOffset: ONE(UInt32, 0);
        case kAudioDevicePropertyStreams:
            return list(streams, sizeof(AudioObjectID), stream_count, room, out, size);
        case kAudioDevicePropertyNominalSampleRate: ONE(Float64, RATE);
        case kAudioDevicePropertyAvailableNominalSampleRates: {
            AudioValueRange only = {RATE, RATE};
            return list(&only, sizeof(AudioValueRange), 1, room, out, size);
        }
        case kAudioDevicePropertyIsHidden: ONE(UInt32, 0);
        case kAudioDevicePropertyZeroTimeStampPeriod: ONE(UInt32, PERIOD_FRAMES);
        case kAudioDevicePropertyClockIsStable: ONE(UInt32, 1);
        case kAudioDevicePropertyPreferredChannelsForStereo: {
            UInt32 pair[2] = {1, 2};
            return one(pair, sizeof(pair), room, out, size);
        }
        case kAudioDevicePropertyPreferredChannelLayout: {
            // An AudioChannelLayout with a description for each channel.
            struct {
                AudioChannelLayoutTag tag;
                AudioChannelBitmap bitmap;
                UInt32 count;
                AudioChannelDescription channels[CHANNELS];
            } layout;
            memset(&layout, 0, sizeof(layout));
            layout.tag = kAudioChannelLayoutTag_UseChannelDescriptions;
            layout.count = CHANNELS;
            layout.channels[0].mChannelLabel = kAudioChannelLabel_Left;
            layout.channels[1].mChannelLabel = kAudioChannelLabel_Right;
            return one(&layout, sizeof(layout), room, out, size);
        }
        default: return kAudioHardwareUnknownPropertyError;
    }
}

static OSStatus stream_property(UInt32 device, Boolean input,
                                const AudioObjectPropertyAddress* address, UInt32 room, void* out,
                                UInt32* size) {
    switch (address->mSelector) {
        case kAudioObjectPropertyBaseClass: ONE(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass: ONE(AudioClassID, kAudioStreamClassID);
        case kAudioObjectPropertyOwner: ONE(AudioObjectID, device_id(device));
        case kAudioObjectPropertyOwnedObjects:
            return list(&device, sizeof(AudioObjectID), 0, room, out, size); // owns nothing
        case kAudioStreamPropertyIsActive: ONE(UInt32, 1);
        case kAudioStreamPropertyDirection: ONE(UInt32, input ? 1 : 0);
        case kAudioStreamPropertyTerminalType:
            ONE(UInt32, input ? kAudioStreamTerminalTypeMicrophone : kAudioStreamTerminalTypeLine);
        case kAudioStreamPropertyStartingChannel: ONE(UInt32, 1);
        case kAudioStreamPropertyLatency: ONE(UInt32, 0);
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat: ONE(AudioStreamBasicDescription, the_format());
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats: {
            AudioStreamRangedDescription only;
            memset(&only, 0, sizeof(only));
            only.mFormat = the_format();
            only.mSampleRateRange.mMinimum = RATE;
            only.mSampleRateRange.mMaximum = RATE;
            return list(&only, sizeof(only), 1, room, out, size);
        }
        default: return kAudioHardwareUnknownPropertyError;
    }
}

// THE one answer about a property. `out` NULL asks for its size only.
static OSStatus property(AudioObjectID object, const AudioObjectPropertyAddress* address,
                         UInt32 qualifier_bytes, const void* qualifier, UInt32 room, void* out,
                         UInt32* size) {
    UInt32 device = 0;
    switch (kind_of(object, &device)) {
        case PLUGIN:
            return plugin_property(address, qualifier_bytes, qualifier, room, out, size);
        case DEVICE:
            return device_property(device, address, qualifier_bytes, qualifier, room, out, size);
        case STREAM_IN: return stream_property(device, true, address, room, out, size);
        case STREAM_OUT: return stream_property(device, false, address, room, out, size);
        default: return kAudioHardwareBadObjectError;
    }
}

// What may be "set": the one rate and the one format, to what they are. A
// program that sets the rate it found there is told yes; any other is told no.
static Boolean may_be_set(AudioObjectID object, const AudioObjectPropertyAddress* address) {
    UInt32 device = 0;
    switch (kind_of(object, &device)) {
        case DEVICE: return address->mSelector == kAudioDevicePropertyNominalSampleRate;
        case STREAM_IN:
        case STREAM_OUT:
            return address->mSelector == kAudioStreamPropertyVirtualFormat ||
                   address->mSelector == kAudioStreamPropertyPhysicalFormat;
        default: return false;
    }
}

// ---------------------------------------------------------------- the driver

static AudioServerPlugInDriverInterface* interface_address;
static AudioServerPlugInDriverRef the_driver = &interface_address;

#define OURS(driver)                                 \
    do {                                             \
        if ((driver) != the_driver) {                \
            return kAudioHardwareBadObjectError;     \
        }                                            \
    } while (0)

static HRESULT query_interface(void* driver, REFIID asked, LPVOID* out) {
    if (driver != the_driver || out == NULL) {
        return E_POINTER;
    }
    CFUUIDRef uuid = CFUUIDCreateFromUUIDBytes(NULL, asked);
    Boolean known = uuid != NULL && (CFEqual(uuid, IUnknownUUID) ||
                                     CFEqual(uuid, kAudioServerPlugInDriverInterfaceUUID));
    if (uuid != NULL) {
        CFRelease(uuid);
    }
    if (!known) {
        *out = NULL;
        return E_NOINTERFACE;
    }
    atomic_fetch_add(&references, 1);
    *out = the_driver;
    return S_OK;
}

static ULONG add_ref(void* driver) {
    if (driver != the_driver) {
        return 0;
    }
    return atomic_fetch_add(&references, 1) + 1;
}

static ULONG release(void* driver) {
    if (driver != the_driver) {
        return 0;
    }
    UInt32 now = atomic_load(&references);
    while (now > 0 && !atomic_compare_exchange_weak(&references, &now, now - 1)) {
    }
    return now > 0 ? now - 1 : 0; // nothing to free: it is all static
}

static OSStatus initialize(AudioServerPlugInDriverRef driver, AudioServerPlugInHostRef host) {
    OURS(driver);
    (void)host; // nothing here ever changes, so the host is never told anything
    pthread_once(&once, set_up);
    return kAudioHardwareNoError;
}

static OSStatus create_device(AudioServerPlugInDriverRef driver, CFDictionaryRef description,
                              const AudioServerPlugInClientInfo* client, AudioObjectID* out) {
    (void)driver, (void)description, (void)client, (void)out;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus destroy_device(AudioServerPlugInDriverRef driver, AudioObjectID device) {
    (void)driver, (void)device;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus a_device(AudioServerPlugInDriverRef driver, AudioObjectID object, UInt32* device) {
    OURS(driver);
    return kind_of(object, device) == DEVICE ? kAudioHardwareNoError : kAudioHardwareBadObjectError;
}

static OSStatus add_client(AudioServerPlugInDriverRef driver, AudioObjectID object,
                           const AudioServerPlugInClientInfo* client) {
    UInt32 device = 0;
    (void)client;
    return a_device(driver, object, &device);
}

static OSStatus remove_client(AudioServerPlugInDriverRef driver, AudioObjectID object,
                              const AudioServerPlugInClientInfo* client) {
    UInt32 device = 0;
    (void)client;
    return a_device(driver, object, &device);
}

// Nothing about a device is ever changed, so there is nothing to perform.
static OSStatus perform_change(AudioServerPlugInDriverRef driver, AudioObjectID object,
                               UInt64 action, void* info) {
    UInt32 device = 0;
    (void)action, (void)info;
    return a_device(driver, object, &device);
}

static OSStatus abort_change(AudioServerPlugInDriverRef driver, AudioObjectID object,
                             UInt64 action, void* info) {
    UInt32 device = 0;
    (void)action, (void)info;
    return a_device(driver, object, &device);
}

static Boolean has_property(AudioServerPlugInDriverRef driver, AudioObjectID object, pid_t client,
                            const AudioObjectPropertyAddress* address) {
    (void)client;
    UInt32 size = 0;
    return driver == the_driver && address != NULL &&
           property(object, address, 0, NULL, 0, NULL, &size) == kAudioHardwareNoError;
}

static OSStatus is_settable(AudioServerPlugInDriverRef driver, AudioObjectID object, pid_t client,
                            const AudioObjectPropertyAddress* address, Boolean* out) {
    OURS(driver);
    (void)client;
    if (address == NULL || out == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    UInt32 size = 0;
    OSStatus status = property(object, address, 0, NULL, 0, NULL, &size);
    if (status == kAudioHardwareNoError) {
        *out = may_be_set(object, address);
    }
    return status;
}

static OSStatus data_size(AudioServerPlugInDriverRef driver, AudioObjectID object, pid_t client,
                          const AudioObjectPropertyAddress* address, UInt32 qualifier_bytes,
                          const void* qualifier, UInt32* out) {
    OURS(driver);
    (void)client;
    if (address == NULL || out == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    return property(object, address, qualifier_bytes, qualifier, 0, NULL, out);
}

static OSStatus get_data(AudioServerPlugInDriverRef driver, AudioObjectID object, pid_t client,
                         const AudioObjectPropertyAddress* address, UInt32 qualifier_bytes,
                         const void* qualifier, UInt32 room, UInt32* size, void* out) {
    OURS(driver);
    (void)client;
    if (address == NULL || size == NULL || out == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    return property(object, address, qualifier_bytes, qualifier, room, out, size);
}

static OSStatus set_data(AudioServerPlugInDriverRef driver, AudioObjectID object, pid_t client,
                         const AudioObjectPropertyAddress* address, UInt32 qualifier_bytes,
                         const void* qualifier, UInt32 bytes, const void* data) {
    OURS(driver);
    (void)client, (void)qualifier_bytes, (void)qualifier;
    if (address == NULL || data == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    UInt32 size = 0;
    OSStatus status = property(object, address, 0, NULL, 0, NULL, &size);
    if (status != kAudioHardwareNoError) {
        return status;
    }
    if (!may_be_set(object, address)) {
        return kAudioHardwareUnsupportedOperationError;
    }
    if (address->mSelector == kAudioDevicePropertyNominalSampleRate) {
        Float64 rate;
        if (bytes != sizeof(Float64)) {
            return kAudioHardwareBadPropertySizeError;
        }
        memcpy(&rate, data, sizeof(Float64));
        return rate == RATE ? kAudioHardwareNoError : kAudioHardwareIllegalOperationError;
    }
    AudioStreamBasicDescription format;
    if (bytes != sizeof(AudioStreamBasicDescription)) {
        return kAudioHardwareBadPropertySizeError;
    }
    memcpy(&format, data, sizeof(format));
    return is_the_format(&format) ? kAudioHardwareNoError : kAudioDeviceUnsupportedFormatError;
}

static OSStatus start_io(AudioServerPlugInDriverRef driver, AudioObjectID object, UInt32 client) {
    UInt32 n = 0;
    (void)client;
    OSStatus status = a_device(driver, object, &n);
    if (status != kAudioHardwareNoError) {
        return status;
    }
    Device* device = &devices[n];
    pthread_mutex_lock(&device->lock);
    if (device->running == UINT32_MAX) {
        status = kAudioHardwareIllegalOperationError;
    } else if (device->running++ == 0) {
        // The first to start it: sample 0 is now, the ring is empty, and
        // the clock says it is a new run of time — all by this one word,
        // later than the start before it. A second client joining changes
        // none of it.
        UInt64 before = atomic_load_explicit(&device->anchor, memory_order_relaxed);
        UInt64 now = mach_absolute_time();
        atomic_store_explicit(&device->anchor, now > before ? now : before + 1,
                              memory_order_release);
    }
    pthread_mutex_unlock(&device->lock);
    return status;
}

static OSStatus stop_io(AudioServerPlugInDriverRef driver, AudioObjectID object, UInt32 client) {
    UInt32 n = 0;
    (void)client;
    OSStatus status = a_device(driver, object, &n);
    if (status != kAudioHardwareNoError) {
        return status;
    }
    Device* device = &devices[n];
    pthread_mutex_lock(&device->lock);
    if (device->running == 0) {
        status = kAudioHardwareIllegalOperationError;
    } else {
        device->running--;
    }
    pthread_mutex_unlock(&device->lock);
    return status;
}

// The device's clock is the Mac's: sample 0 at the start, a time given back
// every PERIOD_FRAMES samples. Worked out from the start each time, so it
// cannot drift from a count kept between calls. The seed is the start's own
// time: a new start, a new seed, and both from one read.
static OSStatus zero_time_stamp(AudioServerPlugInDriverRef driver, AudioObjectID object,
                                UInt32 client, Float64* sample_time, UInt64* host_time,
                                UInt64* seed) {
    UInt32 n = 0;
    (void)client;
    OSStatus status = a_device(driver, object, &n);
    if (status != kAudioHardwareNoError) {
        return status;
    }
    // One read: the start's time, which is the seed too.
    UInt64 anchor = atomic_load_explicit(&devices[n].anchor, memory_order_acquire);
    UInt64 now = mach_absolute_time();
    Float64 ticks_a_period = ticks_a_frame * PERIOD_FRAMES;
    UInt64 periods = now > anchor ? (UInt64)((Float64)(now - anchor) / ticks_a_period) : 0;
    *sample_time = (Float64)periods * PERIOD_FRAMES;
    *host_time = anchor + (UInt64)((Float64)periods * ticks_a_period);
    *seed = anchor;
    return kAudioHardwareNoError;
}

static OSStatus will_do(AudioServerPlugInDriverRef driver, AudioObjectID object, UInt32 client,
                        UInt32 operation, Boolean* will, Boolean* in_place) {
    UInt32 n = 0;
    (void)client;
    OSStatus status = a_device(driver, object, &n);
    if (status != kAudioHardwareNoError) {
        return status;
    }
    Boolean ours = operation == kAudioServerPlugInIOOperationReadInput ||
                   operation == kAudioServerPlugInIOOperationWriteMix;
    if (will != NULL) {
        *will = ours;
    }
    if (in_place != NULL) {
        *in_place = true;
    }
    return kAudioHardwareNoError;
}

static OSStatus begin_io(AudioServerPlugInDriverRef driver, AudioObjectID object, UInt32 client,
                         UInt32 operation, UInt32 frames,
                         const AudioServerPlugInIOCycleInfo* cycle) {
    UInt32 n = 0;
    (void)client, (void)operation, (void)frames, (void)cycle;
    return a_device(driver, object, &n);
}

static OSStatus end_io(AudioServerPlugInDriverRef driver, AudioObjectID object, UInt32 client,
                       UInt32 operation, UInt32 frames,
                       const AudioServerPlugInIOCycleInfo* cycle) {
    UInt32 n = 0;
    (void)client, (void)operation, (void)frames, (void)cycle;
    return a_device(driver, object, &n);
}

// The sound thread: what is played goes into the ring at its sample time,
// what is heard comes out of it at its own. No lock, no allocation, no call
// that can wait.
static OSStatus do_io(AudioServerPlugInDriverRef driver, AudioObjectID object,
                      AudioObjectID stream, UInt32 client, UInt32 operation, UInt32 frames,
                      const AudioServerPlugInIOCycleInfo* cycle, void* main_buffer,
                      void* secondary_buffer) {
    UInt32 n = 0, of = 0;
    (void)client, (void)secondary_buffer;
    OSStatus status = a_device(driver, object, &n);
    if (status != kAudioHardwareNoError) {
        return status;
    }
    Kind kind = kind_of(stream, &of);
    if ((kind != STREAM_IN && kind != STREAM_OUT) || of != n) {
        return kAudioHardwareBadObjectError;
    }
    if (cycle == NULL || main_buffer == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    Device* device = &devices[n];
    new_start_empties(device);
    SInt64 at = 0;
    if (operation == kAudioServerPlugInIOOperationReadInput && kind == STREAM_IN) {
        if (whole(device, 0, &cycle->mInputTime, &at)) {
            heard(device, at, (Float32*)main_buffer, frames);
        } else { // a time that is no time: silence
            memset(main_buffer, 0, (size_t)frames * CHANNELS * sizeof(Float32));
        }
    } else if (operation == kAudioServerPlugInIOOperationWriteMix && kind == STREAM_OUT) {
        if (whole(device, 1, &cycle->mOutputTime, &at)) {
            played(device, at, (const Float32*)main_buffer, frames);
        }
    }
    return kAudioHardwareNoError;
}

static AudioServerPlugInDriverInterface the_interface = {
    NULL,
    query_interface,
    add_ref,
    release,
    initialize,
    create_device,
    destroy_device,
    add_client,
    remove_client,
    perform_change,
    abort_change,
    has_property,
    is_settable,
    data_size,
    get_data,
    set_data,
    start_io,
    stop_io,
    zero_time_stamp,
    will_do,
    begin_io,
    do_io,
    end_io,
};

static AudioServerPlugInDriverInterface* interface_address = &the_interface;

// The factory named in Info.plist: what the sound server calls to get the driver.
__attribute__((visibility("default"))) void* NidaAudio_Create(CFAllocatorRef allocator,
                                                              CFUUIDRef type) {
    (void)allocator;
    if (type == NULL || !CFEqual(type, kAudioServerPlugInTypeUUID)) {
        return NULL;
    }
    pthread_once(&once, set_up);
    atomic_fetch_add(&references, 1);
    return the_driver;
}
