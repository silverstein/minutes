// Production no-op replacement for transcribe.cpp's src/transcribe-debug.cpp.
//
// Why this exists (RFC 0010 Section 3.2, Astra 6.3 P0 #5):
// Upstream src/transcribe-debug.cpp maintains unsynchronized process-global
// state (g_initialized, g_enabled, g_dump_dir, g_name_prefix_stack), reads
// TRANSCRIBE_DUMP_DIR at runtime, and writes raw speech-derived tensors and
// JSON sidecars to disk during Parakeet inference.
//
// Linking this translation unit with whole-archive before libtranscribe.a
// satisfies every symbol in namespace transcribe::debug without ever pulling
// transcribe-debug.cpp.o from libtranscribe.a. As a result:
//   1. Zero TRANSCRIBE_DUMP_DIR code or string literals exist in the shipped cdylib.
//   2. Zero unsynchronized mutable globals exist in transcribe::debug.
//   3. All calls are thread-safe, side-effect-free no-ops.

struct ggml_tensor;

namespace transcribe::debug {

bool init() {
    return false;
}

bool enabled() {
    return false;
}

const char * dump_dir() {
    return nullptr;
}

bool validation_hooks_enabled() {
    return false;
}

bool dump_all_blocks_requested() {
    return false;
}

const char * dump_sub_blocks_spec() {
    return nullptr;
}

void push_name_prefix(const char * /*prefix*/) {}

void pop_name_prefix() {}

void mark_tensor_for_dump(struct ggml_tensor * /*tensor*/) {}

void dump_tensor(const char * /*name*/,
                 const struct ggml_tensor * /*tensor*/,
                 const char * /*stage*/) {}

void dump_host_f32(const char * /*name*/,
                   const float * /*data*/,
                   long long /*n_elem*/,
                   const long long * /*shape*/,
                   int /*n_dims*/,
                   const char * /*stage*/) {}

}  // namespace transcribe::debug
