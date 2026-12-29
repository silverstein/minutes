/*
 * minutes_transcribe.h - Public C ABI for the isolated Minutes transcribe.cpp plugin.
 *
 * Contract (RFC 0010 Section 4):
 * - ABI version: callers MUST check minutes_transcribe_abi_version() ==
 *   MINUTES_TRANSCRIBE_ABI_VERSION before invoking any other function.
 * - Unwind safety: every entry point catches panics internally and reports
 *   failures via its return value and optional error buffer.
 * - Error buffer (`err_buf`, `err_len`):
 *   - May be NULL or have `err_len == 0` if the caller does not want detail.
 *   - When `err_buf != NULL && err_len > 0`, on error the plugin writes a
 *     UTF-8 safe, NUL-terminated message truncated to fit within `err_len`
 *     bytes (never splitting a multi-byte UTF-8 codepoint).
 * - Ownership:
 *   - Every non-NULL `char *` returned by probe or run functions is heap
 *     allocated by the plugin and MUST be freed with
 *     `minutes_transcribe_free_string`. Passing NULL is a safe no-op.
 *   - Input pointers (`init_json`, `load_json`, `run_options_json`, `samples`)
 *     are borrowed only for the duration of the call.
 * - Concurrency & Lifetime:
 *   - Call `minutes_transcribe_init` ONCE at process startup before probing,
 *     loading models, or spawning threads that use the plugin.
 *   - Models and operations are addressed by opaque non-zero `uint64_t` IDs.
 *   - At most one compute operation may run per `model_id` at a time; concurrent
 *     runs against the same `model_id` fail cleanly with a busy error.
 *   - `minutes_transcribe_cancel_op(engine, op_id)` is thread-safe and may be
 *     called concurrently from another thread. Stale or unknown `op_id` values
 *     are harmless no-ops.
 *   - `minutes_transcribe_model_unload(engine, model_id)` closes admission for
 *     that model and cancels any active operation on it; underlying native
 *     resources are freed automatically once any in-flight call exits.
 *   - `minutes_transcribe_engine_destroy(engine)` MUST only be called after
 *     all threads have finished calling functions with `engine`.
 */

#ifndef MINUTES_TRANSCRIBE_H
#define MINUTES_TRANSCRIBE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define MINUTES_TRANSCRIBE_ABI_VERSION 1u

/* Report the C ABI version implemented by this plugin. */
uint32_t minutes_transcribe_abi_version(void);

/* Free a UTF-8 string returned by this plugin. Safe to call with NULL. */
void minutes_transcribe_free_string(char *ptr);

/*
 * Startup-only initialization (installs process-wide logging hook and optional
 * backend mask). `init_json` may be NULL or a JSON object:
 *   { "allowed_backends": "auto" | "cpu" | "metal" | "vulkan" }
 * Returns 0 on success, non-zero on error.
 */
int32_t minutes_transcribe_init(const char *init_json,
                                char *err_buf,
                                size_t err_len);

/*
 * Return a newly allocated JSON string describing plugin version, build
 * metadata, and registered compute devices. Returns NULL on error.
 * Caller owns the returned string and must free it with
 * `minutes_transcribe_free_string`.
 */
char *minutes_transcribe_probe_json(char *err_buf, size_t err_len);

/*
 * Create a new engine instance owning model and active-operation tables.
 * Returns NULL on error.
 */
void *minutes_transcribe_engine_create(char *err_buf, size_t err_len);

/*
 * Destroy an engine instance created by `minutes_transcribe_engine_create`.
 * Safe to call with NULL. Callers must ensure no other thread is concurrently
 * invoking plugin functions on `engine`.
 */
void minutes_transcribe_engine_destroy(void *engine);

/*
 * Load a verified GGUF model into `engine`.
 * `load_json` is a required JSON object:
 *   {
 *     "model_path": "/abs/path/to/model.gguf",
 *     "model_id": "parakeet-tdt-0.6b-v3-q8_0",
 *     "model_sha256": "...",
 *     "backend": "auto" | "cpu" | "metal" | "vulkan",
 *     "no_mmap": false
 *   }
 * Returns a non-zero `model_id` on success, or 0 on error.
 */
uint64_t minutes_transcribe_model_load(void *engine,
                                       const char *load_json,
                                       char *err_buf,
                                       size_t err_len);

/*
 * Close admission for `model_id`, request cooperative cancellation of any
 * in-flight operation on it, and release the engine's table handle.
 * Returns 0 on success, non-zero if `engine` is NULL or `model_id` was not found.
 */
int32_t minutes_transcribe_model_unload(void *engine, uint64_t model_id);

/*
 * Cooperatively cancel an in-flight operation identified by `op_id`.
 * Safe to call from any thread while `engine` is alive.
 * Returns 0 if an active operation was signaled, 1 if `op_id` was not active
 * (stale/unknown no-op), or -1 on invalid arguments.
 */
int32_t minutes_transcribe_cancel_op(void *engine, uint64_t op_id);

/*
 * Synchronously transcribe a bounded 16 kHz mono float32 PCM buffer in [-1, 1].
 * - `op_id` MUST be non-zero and strictly greater than every `op_id` previously
 *   admitted on this `engine` instance (engine-lifetime monotonic IDs prevent
 *   delayed cancellations of completed ops from canceling later ops).
 * - `sample_count` MUST be in [1, 960000] (up to 60 seconds at 16 kHz) and all
 *   samples MUST be finite and within [-1.0, 1.0].
 * - `run_options_json` may be NULL or a JSON object:
 *   {
 *     "language": "en",
 *     "threads": 4,
 *     "timestamps": "word" | "segment" | "auto" | "none",
 *     "vocabulary": ["term1", "term2"]
 *   }
 * Returns a newly allocated UTF-8 JSON envelope (`schema_version = 1`) on
 * success, or NULL on error. Caller must free with
 * `minutes_transcribe_free_string`.
 */
char *minutes_transcribe_run_pcm(void *engine,
                                 uint64_t model_id,
                                 uint64_t op_id,
                                 const float *samples,
                                 size_t sample_count,
                                 const char *run_options_json,
                                 char *err_buf,
                                 size_t err_len);

#ifdef __cplusplus
}
#endif

#endif /* MINUTES_TRANSCRIBE_H */
