// Runtime for Blood component bindings: tasks, waiting, cancellation, shields.
// It knows nothing about any WIT interface.
#ifndef WIT_BLOOD_RT_H
#define WIT_BLOOD_RT_H
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include "rt_config.h"

#define WASM_IMPORT(module, name) __attribute__((import_module(module), import_name(name)))
#define WASM_EXPORT(name) __attribute__((export_name(name)))

// Variant cases of different types share a flat value by its bits.
static inline int32_t rt_f2i(float f) { return ((union { float f; int32_t i; }){ .f = f }).i; }
static inline float rt_i2f(int32_t i) { return ((union { int32_t i; float f; }){ .i = i }).f; }
static inline int64_t rt_d2l(double d) { return ((union { double d; int64_t l; }){ .d = d }).l; }
static inline double rt_l2d(int64_t l) { return ((union { int64_t l; double d; }){ .l = l }).d; }

// Frees what a value in memory owns: always its heap memory, and its handles
// only when they have not moved to someone else.
typedef void (*rt_free_fn)(uint8_t *value, bool handles);

// The canonical built-ins of one stream or future type.
typedef struct {
  uint32_t (*read)(uint32_t h, uint8_t *buf, uint32_t n);
  uint32_t (*write)(uint32_t h, uint8_t *buf, uint32_t n);
  uint32_t (*cancel_read)(uint32_t h);
  uint32_t (*cancel_write)(uint32_t h);
  void (*drop_readable)(uint32_t h);
  void (*drop_writable)(uint32_t h);
  rt_free_fn free_item; // NULL when items own nothing
  uint32_t size;
  bool future;
} rt_vt;

enum { RT_CALL, RT_READ, RT_WRITE };

typedef struct rt_op {
  uint8_t kind;
  bool busy;        // the host may still touch our memory
  bool ended;       // streams and futures: nothing more will be transferred
  bool taken;       // calls: the result has been read, and its handles moved
  uint32_t h;       // the waitable
  // Calls. `args` and `out` are blocks from `rt_block`.
  uint32_t outcome; // subtask state
  void *owner;      // the task that started it, while it runs
  uint8_t *args, *out;
  rt_free_fn free_args, free_out;
  // Streams and futures. Reading: items [off, count) are unread. Writing: they
  // are unsent.
  const rt_vt *vt;
  uint8_t *buf;
  uint32_t count, off;
  struct rt_op *next; // in a task's list of background writes, or among the orphans
} rt_op;

// Memory for list contents. Empty lists get an aligned dummy pointer.
void *rt_alloc(uint32_t n);
void rt_free(void *p, uint32_t n);
// Memory for one arguments or result block, released with `rt_block_free`.
void *rt_block(uint32_t n);
void rt_block_free(void *p);

// Takes ownership of `args`. Pass the status of the async-lowered import to
// `rt_started`.
rt_op *rt_call(uint8_t *args, rt_free_fn free_args, uint32_t out_size, rt_free_fn free_out);
uint32_t rt_started(rt_op *op, uint32_t status);
uint32_t rt_reader(const rt_vt *vt, uint32_t h);
uint32_t rt_writer(const rt_vt *vt, uint32_t h);

// Runs `body(state, args)` as a task of an async export.
typedef void (*rt_body)(uint64_t state, uint8_t *args);
int32_t rt_spawn(rt_body body, uint64_t state, uint8_t *args);
int32_t rt_callback(uint32_t event, uint32_t waitable, uint32_t code);
// Around the body of a sync export.
void *rt_sync_enter(void);
void rt_sync_exit(void *task);
// Records that the current task has called `task.return`.
void rt_returned(void);
#endif
