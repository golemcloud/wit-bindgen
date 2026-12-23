// Single-threaded coroutines for Blood: Binaryen's Asyncify pass unwinds and
// rewinds a Blood call stack at each wait. Every other async export can run
// while a task is parked.
//
// Native builds, such as `blood test`, leave almost all of this out.
#ifdef __wasm__
#include "rt.h"
#include <stdlib.h>
#include <string.h>

#define ROOT(name) WASM_IMPORT("$root", name) extern
ROOT("[subtask-cancel]") uint32_t subtask_cancel(uint32_t);
ROOT("[subtask-drop]") void subtask_drop(uint32_t);
ROOT("[waitable-set-new]") uint32_t waitable_set_new(void);
ROOT("[waitable-set-drop]") void waitable_set_drop(uint32_t);
ROOT("[waitable-set-wait]") uint32_t waitable_set_wait(uint32_t set, uint32_t *event);
ROOT("[waitable-join]") void waitable_join(uint32_t waitable, uint32_t set);
ROOT("[context-get-0]") void *context_get(void);
ROOT("[context-set-0]") void context_set(void *);
WASM_IMPORT("[export]$root", "[task-cancel]") extern void task_cancel(void);

enum { STARTING, STARTED, RETURNED, STARTED_CANCELLED, RETURNED_CANCELLED };
enum { COMPLETED, DROPPED, CANCELLED };
enum { EVENT_NONE, EVENT_CANCEL = 6 };
enum { CODE_EXIT, CODE_YIELD, CODE_WAIT };
#define BLOCKED 0xffffffffu
#define WAIT_ON(set) (CODE_WAIT | ((set) << 4))

#define ASYNCIFY(name) WASM_IMPORT("asyncify", name) extern
ASYNCIFY("start_unwind") void start_unwind(void *);
ASYNCIFY("stop_unwind") void stop_unwind(void);
ASYNCIFY("start_rewind") void start_rewind(void *);
ASYNCIFY("stop_rewind") void stop_rewind(void);

// The shadow stack pointer, read and moved in plain C: Blood refuses inline
// assembly in packages that it downloads.
//
// A function without locals has its frame where its caller's stack ends.
// `optnone` keeps two reads from being merged into one.
__attribute__((noinline, optnone)) static uint32_t sp_get(void) {
  return (uint32_t)__builtin_frame_address(0);
}

// Size of a task's shadow stack, and of the buffer Asyncify saves locals in.
// Asyncify checks the end of its buffer; `check_stack` looks after the stack.
#define STACK 262144
#define BUFFER 65536
// The lowest bytes of a stack hold a pattern that an overflow destroys. They are
// more than the locals of one large function, which could skip a smaller guard.
#define GUARD 8192
#define GUARD_WORD 0x5afe57acu
// A task yields after this many waits in a row that did not have to park, so
// that a source that is always ready cannot starve other tasks.
#define MAX_FAST 64

// Blood runtime state that belongs to one call stack. Each task owns a copy,
// and `swap_ctx` exchanges it with the live one.
#define BLOOD_TLS(type, name) extern _Thread_local __attribute__((visibility("hidden"))) type name
BLOOD_TLS(void *, __blood_arena_base);
BLOOD_TLS(uint64_t, __blood_arena_wm);
BLOOD_TLS(void *, __blood_arena_drops);
BLOOD_TLS(void *, __blood_export_frame);
BLOOD_TLS(void *, __blood_active_scope);
typedef struct {
  void *base;
  uint64_t wm;
  void *drops, *frame, *scope;
} blood_ctx;
#define SWAP(a, b) do { __typeof__(a) x_ = (a); (a) = (b); (b) = x_; } while (0)
__attribute__((noinline)) static void swap_ctx(blood_ctx *c) {
  SWAP(c->base, __blood_arena_base);
  SWAP(c->wm, __blood_arena_wm);
  SWAP(c->drops, __blood_arena_drops);
  SWAP(c->frame, __blood_export_frame);
  SWAP(c->scope, __blood_active_scope);
}

typedef struct {
  struct { uint32_t cur, end; } asyncify; // Asyncify's header, must stay first
  rt_body body;
  uint64_t state;
  uint8_t *args;
  uint32_t sp, set;
  bool suspended, rewinding, yielding, cancelled, returned, expired, in_state;
  rt_op **ops;     // what the task is parked on; the array lives on its own stack
  uint32_t nops;
  uint32_t fast;   // waits in a row that did not park
  uint32_t shield; // depth
  uint32_t blocking; // depth
  uint64_t grace;  // of the outermost shield, in nanoseconds
  uint32_t timer;  // the running grace timer, or 0
  rt_op *writes;   // writes that nobody waits for
  uint32_t calls;  // calls that it started and that still run
  uint32_t note;   // belongs to the library on top
  bool draining;   // the body is done, only `writes` are left
  blood_ctx ctx;   // while the task is not running
  uint8_t *buffer, *stack;
} task;
static task *cur; // NULL outside async exports, where waiting is impossible

// Mistakes that end the instance. Their names show up in the stack trace, and
// the number keeps the optimizer from merging them into one function.
static volatile uint32_t mistake;
#define MISTAKE(name) __attribute__((noinline, noreturn)) static void name(void) { \
    mistake = __LINE__; __builtin_trap(); }
MISTAKE(blood_task_stack_overflow)
MISTAKE(blood_invocation_ended_before_its_call)
MISTAKE(blood_invocation_failed_with_cancelled_but_was_not)
MISTAKE(blood_sync_export_cannot_wait_for_call)
MISTAKE(blood_sync_export_called_inside_with_state)
MISTAKE(blood_stream_passed_on_after_reading_from_it)
MISTAKE(blood_sync_export_cannot_write_in_background)

// Ends the instance when the task has used more than its stack. Going on would
// answer with, or save, whatever the overflow left of the heap.
static void check_stack(void) {
  if (!cur) return;
  if (sp_get() < (uint32_t)cur->stack + GUARD) blood_task_stack_overflow();
  const uint32_t *guard = (const uint32_t *)cur->stack;
  for (uint32_t i = 0; i < GUARD / 4; i++)
    if (guard[i] != GUARD_WORD) blood_task_stack_overflow();
}

static uint32_t live_tasks, live_ops;
uint32_t rt_live_tasks(void) { return live_tasks; }
uint32_t rt_live_ops(void) { return live_ops; }

// ---- memory

void *rt_alloc(uint32_t n) { return n ? rt_block(n) : (void *)16; }
void rt_free(void *p, uint32_t n) { if (n) free(p); }
void *rt_block(uint32_t n) {
  void *p = malloc(n ? n : 1);
  if (!p) __builtin_trap();
  return p;
}
void rt_block_free(void *p) { free(p); }
void rt_load(const void *p, uint8_t *bytes, size_t n) { if (n) memcpy(bytes, p, n); }
void rt_store(void *p, const uint8_t *bytes, size_t n) { if (n) memcpy(p, bytes, n); }

#define RT_VALUE(name, type) \
  type rt_get_##name(const type *p) { return *p; } \
  void rt_set_##name(type *p, type v) { *p = v; }
RT_VALUE(u8, uint8_t)
RT_VALUE(u16, uint16_t)
RT_VALUE(u32, uint32_t)
RT_VALUE(u64, uint64_t)
RT_VALUE(i8, int8_t)
RT_VALUE(i16, int16_t)
RT_VALUE(i32, int32_t)
RT_VALUE(i64, int64_t)
RT_VALUE(f32, float)
RT_VALUE(f64, double)

__attribute__((weak, export_name("cabi_realloc")))
void *cabi_realloc(void *old, size_t old_size, size_t align, size_t size) {
  (void)old_size;
  if (size == 0) return (void *)align;
  void *p = realloc(old, size);
  if (!p) __builtin_trap();
  return p;
}

// ---- parking

// Called with the Blood stack on top.
__attribute__((noinline)) static void park(void) {
  if (cur->rewinding) {
    cur->rewinding = false;
    stop_rewind();
    return;
  }
  // `with_state` borrows the context, so safe code cannot get here inside it.
  if (cur->in_state) __builtin_trap();
  check_stack();
  cur->sp = sp_get();
  cur->suspended = true;
  cur->asyncify.cur = (uint32_t)cur->buffer;
  cur->asyncify.end = (uint32_t)cur->buffer + BUFFER;
  start_unwind(cur);
}

// A shield delays cancellation until it ends or its grace period is used up.
static bool stopping(task *t) { return t->cancelled && (!t->shield || t->expired); }

void rt_state_flag(uint32_t on) { if (cur) cur->in_state = on; }

// A number that a library keeps for each task. It starts as 0.
uint32_t rt_note(void) { return cur ? cur->note : 0; }
void rt_set_note(uint32_t n) { if (cur) cur->note = n; }

#ifdef RT_CLOCK_MODULE
WASM_IMPORT(RT_CLOCK_MODULE, "[async-lower]wait-for") extern uint32_t wait_for(uint64_t ns);

// The grace period starts once the task is both cancelled and shielded.
static void start_grace(task *t) {
  uint32_t s = wait_for(t->grace);
  if ((s & 0xf) == RETURNED) {
    t->expired = true;
    return;
  }
  t->timer = s >> 4;
  waitable_join(t->timer, t->set);
}
void rt_shield_enter(uint64_t grace_ms) {
  if (!cur) __builtin_trap();
  if (cur->shield++) return;
  cur->grace = grace_ms > UINT64_MAX / 1000000 ? UINT64_MAX : grace_ms * 1000000;
  if (cur->cancelled) start_grace(cur);
}
void rt_shield_exit(void) {
  if (--cur->shield) return;
  if (cur->timer) {
    waitable_join(cur->timer, 0);
    subtask_cancel(cur->timer);
    subtask_drop(cur->timer);
    cur->timer = 0;
  }
  cur->expired = false;
}
#else
static void start_grace(task *t) { (void)t; }
#endif

// Inside, a wait stops the whole instance: no other task can run before it ends.
void rt_block_enter(void) {
  if (!cur) __builtin_trap();
  cur->blocking++;
}
void rt_block_exit(void) { cur->blocking--; }

// ---- operations

static rt_op *op_new(uint8_t kind) {
  rt_op *op = rt_block(sizeof *op);
  memset(op, 0, sizeof *op);
  op->kind = kind;
  live_ops++;
  return op;
}
static void op_free(rt_op *op) {
  free(op);
  live_ops--;
}

// Records what the host reported for a busy operation.
static void settle(rt_op *op, uint32_t code) {
  if (op->kind == RT_CALL) {
    op->outcome = code & 0xf;
    if (op->outcome < RETURNED) return;
    subtask_drop(op->h);
    op->h = 0;
    ((task *)op->owner)->calls--;
  } else {
    uint32_t state = code & 0xf;
    uint32_t n = op->vt->future ? state == COMPLETED : code >> 4;
    if (op->kind == RT_READ) op->count = n;
    else op->off += n;
    if (state == DROPPED || (op->vt->future && n)) op->ended = true;
  }
  op->busy = false;
}

static bool deliver(task *t, uint32_t waitable, uint32_t code);

// Waits until one of the first `want` operations is ready and returns its index,
// or UINT32_MAX when the task is cancelled. The others make progress meanwhile.
uint32_t rt_wait_first(rt_op **ops, size_t n, uint32_t want) {
  if (!cur || !want || want > n) __builtin_trap();
  if (!cur->blocking && ++cur->fast >= MAX_FAST) {
    cur->fast = 0;
    cur->yielding = true;
    park();
  }
  if (stopping(cur)) return UINT32_MAX;
  for (;;) {
    for (uint32_t i = 0; i < want; i++)
      if (!ops[i]->busy) return i;
    if (stopping(cur)) return UINT32_MAX;
    for (uint32_t i = 0; i < n; i++)
      if (ops[i]->busy) waitable_join(ops[i]->h, cur->set);
    cur->ops = ops;
    cur->nops = n;
    if (cur->blocking) {
      uint32_t event[2];
      waitable_set_wait(cur->set, event);
      deliver(cur, event[0], event[1]);
    } else {
      cur->fast = 0;
      park();
    }
    cur->ops = NULL;
    cur->nops = 0;
    for (uint32_t i = 0; i < n; i++)
      if (ops[i]->h) waitable_join(ops[i]->h, 0);
  }
}

uint32_t rt_wait(rt_op **ops, size_t n) { return rt_wait_first(ops, n, (uint32_t)n); }
// Whether the operation still runs, in a task that could wait for it.
uint32_t rt_busy(rt_op *op) { return cur && op->busy; }

rt_op *rt_call(uint8_t *args, rt_free_fn free_args, uint32_t out_size, rt_free_fn free_out) {
  rt_op *op = op_new(RT_CALL);
  op->args = args;
  op->free_args = free_args;
  op->out = rt_block(out_size);
  op->free_out = free_out;
  return op;
}
uint32_t rt_started(rt_op *op, uint32_t status) {
  op->outcome = status & 0xf;
  if (op->outcome != RETURNED) {
    if (!cur) blood_sync_export_cannot_wait_for_call();
    op->h = status >> 4;
    op->busy = true;
    op->owner = cur;
    cur->calls++;
  }
  return (uint32_t)op;
}

// ---- closing

// Cancelling waits until the other side has let go. A host does so at once;
// another component may take its time, and stops all tasks until then. The
// variants that do not wait are a feature that Golem has not enabled.
static void stop(rt_op *op) {
  if (!op->busy) return;
  settle(op, op->kind == RT_CALL ? subtask_cancel(op->h)
           : op->kind == RT_READ ? op->vt->cancel_read(op->h)
                                 : op->vt->cancel_write(op->h));
}
static void free_items(rt_op *op) {
  // The host copies written items out, so sent ones still own memory here, while
  // their handles have moved. Items that were read and taken own nothing.
  if (!op->vt->free_item) return;
  for (uint32_t i = op->kind == RT_READ ? op->off : 0; i < op->count; i++)
    op->vt->free_item(op->buf + i * op->vt->size, i >= op->off);
}
// Frees an operation that has ended.
static void dispose(rt_op *op) {
  if (op->kind == RT_CALL) {
    // The callee owns the argument handles unless it never started.
    if (op->free_args) op->free_args(op->args, op->outcome == STARTED_CANCELLED);
    if (op->free_out && op->outcome == RETURNED) op->free_out(op->out, !op->taken);
    rt_block_free(op->args);
    rt_block_free(op->out);
  } else {
    free_items(op);
    if (op->kind == RT_READ) op->vt->drop_readable(op->h);
    else op->vt->drop_writable(op->h);
    free(op->buf);
  }
  op_free(op);
}
// A sync export may not wait, and so not cancel either. A stream, future or call
// of a task that it closes too early goes on until the next task starts or
// continues, and ends there.
static rt_op *orphans;

static void close_op(rt_op *op) {
  if (op->busy && !cur) {
    op->next = orphans;
    orphans = op;
    return;
  }
  stop(op);
  dispose(op);
}
static void close_orphans(void) {
  while (orphans) {
    rt_op *op = orphans;
    orphans = op->next;
    close_op(op);
  }
}

uint32_t rt_call_out(rt_op *op) { return (uint32_t)op->out; }
void rt_call_close(rt_op *op, uint32_t taken) {
  op->taken = taken;
  close_op(op);
}

static uint32_t end_new(uint8_t kind, const rt_vt *vt, uint32_t h) {
  rt_op *op = op_new(kind);
  op->vt = vt;
  op->h = h;
  return (uint32_t)op;
}
uint32_t rt_reader(const rt_vt *vt, uint32_t h) { return end_new(RT_READ, vt, h); }
uint32_t rt_writer(const rt_vt *vt, uint32_t h) { return end_new(RT_WRITE, vt, h); }
static void buf_reserve(rt_op *op, uint32_t n) {
  uint32_t size;
  if (__builtin_mul_overflow(n, op->vt->size, &size)) __builtin_trap();
  op->buf = realloc(op->buf, size ? size : 1);
  if (!op->buf) __builtin_trap();
}

// Starts a read of up to `max` items unless one is running or items are left.
void rt_read_arm(rt_op *op, uint32_t max) {
  if (op->busy || op->ended || op->off < op->count) return;
  op->off = op->count = 0;
  buf_reserve(op, max);
  op->busy = true;
  uint32_t code = op->vt->read(op->h, op->buf, max);
  if (code != BLOCKED) settle(op, code);
}
uint32_t rt_read_left(rt_op *op) { return op->count - op->off; }
uint32_t rt_ended(rt_op *op) { return op->ended; }
// The caller owns the item, but not the memory it is in.
uint32_t rt_read_item(rt_op *op) { return (uint32_t)(op->buf + op->off++ * op->vt->size); }
// The same for all items that are there: the caller copies them.
uint32_t rt_read_items(rt_op *op) {
  uint32_t p = (uint32_t)(op->buf + op->off * op->vt->size);
  op->off = op->count;
  return p;
}
void rt_item_free(rt_op *op, uint8_t *item) { if (op->vt->free_item) op->vt->free_item(item, false); }
void rt_read_close(rt_op *op) { close_op(op); }
// Gives up the readable end so that it can be passed on. Items that were read
// ahead cannot be put back, so passing it on then would lose them.
uint32_t rt_read_whole(rt_op *op) {
  stop(op);
  return op->off == op->count && !op->ended;
}
uint32_t rt_read_release(rt_op *op) {
  if (!rt_read_whole(op)) blood_stream_passed_on_after_reading_from_it();
  uint32_t h = op->h;
  free(op->buf);
  op_free(op);
  return h;
}

uint32_t rt_write_reserve(rt_op *op, uint32_t n) {
  op->off = 0;
  op->count = n;
  buf_reserve(op, n);
  return (uint32_t)op->buf;
}
void rt_write_arm(rt_op *op) {
  if (op->busy || op->ended || op->off == op->count) return;
  op->busy = true;
  uint32_t code = op->vt->write(op->h, op->buf + op->off * op->vt->size, op->count - op->off);
  if (code != BLOCKED) settle(op, code);
}
uint32_t rt_write_sent(rt_op *op) { return op->off; }
// Stops a write and frees its items.
void rt_write_flush(rt_op *op) {
  stop(op);
  free_items(op);
  op->off = op->count = 0;
}
void rt_write_close(rt_op *op) { close_op(op); }

// ---- background writes

// Sends what is left, and frees the operation once nothing is. Returns whether
// it still runs.
static bool advance(rt_op *op) {
  while (!op->busy && !op->ended && op->off < op->count) rt_write_arm(op);
  if (op->busy) return true;
  rt_write_close(op);
  return false;
}
// Leaves a write to the task, which ends after its last write has. A future
// must get its value before it can be dropped, so there is no way to stop one.
void rt_write_background(rt_op *op) {
  if (!cur) blood_sync_export_cannot_write_in_background();
  if (!advance(op)) return;
  waitable_join(op->h, cur->set);
  op->next = cur->writes;
  cur->writes = op;
}
// Handles an event of a background write. Returns false for other waitables.
static bool background_event(task *t, uint32_t waitable, uint32_t code) {
  for (rt_op **at = &t->writes; *at; at = &(*at)->next) {
    rt_op *op = *at;
    if (op->h != waitable) continue;
    settle(op, code);
    rt_op *next = op->next;
    // The end leaves the set before it is dropped, and returns when it is busy.
    waitable_join(waitable, 0);
    if (advance(op)) waitable_join(waitable, t->set);
    else *at = next;
    return true;
  }
  return false;
}

// Handles an event that the host reported. Returns whether the task has
// something to do now.
static bool deliver(task *t, uint32_t waitable, uint32_t code) {
  if (background_event(t, waitable, code)) return false;
  if (waitable == t->timer) {
    if ((code & 0xf) < RETURNED) return false;
    subtask_drop(t->timer);
    t->timer = 0;
    t->expired = true;
    return true;
  }
  uint32_t i = 0;
  while (i < t->nops && t->ops[i]->h != waitable) i++;
  if (i == t->nops) __builtin_trap();
  settle(t->ops[i], code);
  return !t->ops[i]->busy; // the call may have only started
}

// ---- tasks

void rt_returned(void) {
  if (!cur || cur->returned) __builtin_trap();
  check_stack(); // before the host sees the result
  cur->returned = true;
}

// A sync export can be called while a task waits inside `golem.blocking`. It is no
// part of that task: it may not wait, nor leave calls or writes to it.
void *rt_sync_enter(void) {
  task *t = cur;
  if (t && t->in_state) blood_sync_export_called_inside_with_state();
  cur = NULL;
  return t;
}
void rt_sync_exit(void *t) { cur = t; }

// Whether waits fail from now on. Inside a shield they do not yet.
uint32_t rt_is_cancelled(void) { return cur && stopping(cur); }
uint32_t rt_has_returned(void) { return cur && cur->returned; }
__attribute__((noinline)) static void enter(void) { cur->body(cur->state, cur->args); }

// Runs the task on its own stack, and returns with the stack of the host.
//
// `alloca` subtracts its size from the stack pointer. The subtraction wraps around,
// so this reaches any address, up or down, that is a multiple of 16. The return
// restores the pointer from a local, even when `enter` left it at a parked call.
//
// The call of `start_rewind` belongs here: Asyncify leaves its callers alone, but
// would unwind any other function that `enter` returns to.
static void *volatile moved_to; // only keeps the `alloca` alive
__attribute__((noinline)) static void run_on_stack(task *t) {
  if (t->rewinding) start_rewind(t);
  // The memory there can belong to a parked call, so nothing may write to it.
  moved_to = __builtin_alloca(sp_get() - t->sp);
  enter();
  check_stack();
}

static int32_t finish(task *t) {
  if (t->writes) return WAIT_ON(t->set);
  waitable_set_drop(t->set);
  free(t);
  live_tasks--;
  return CODE_EXIT;
}
__attribute__((noinline)) static int32_t run(task *t) {
  cur = t;
  close_orphans();
  if (t->suspended) {
    t->suspended = false;
    t->rewinding = true;
  }
  swap_ctx(&t->ctx);
  run_on_stack(t);
  swap_ctx(&t->ctx);
  cur = NULL;
  if (t->suspended) {
    stop_unwind();
    if (!t->yielding) return WAIT_ON(t->set);
    t->yielding = false;
    return CODE_YIELD;
  }
  // The host needs the task when the call ends, and traps if it is gone.
  if (t->calls) blood_invocation_ended_before_its_call();
  if (!t->returned) {
    if (!t->cancelled) blood_invocation_failed_with_cancelled_but_was_not();
    task_cancel();
  }
  free(t->buffer);
  free(t->stack);
  t->draining = true;
  return finish(t);
}
int32_t rt_spawn(rt_body body, uint64_t state, uint8_t *args) {
  task *t = rt_block(sizeof *t);
  memset(t, 0, sizeof *t);
  t->body = body;
  t->state = state;
  t->args = args;
  t->set = waitable_set_new();
  t->buffer = rt_block(BUFFER);
  t->stack = rt_block(STACK);
  for (uint32_t i = 0; i < GUARD / 4; i++) ((uint32_t *)t->stack)[i] = GUARD_WORD;
  t->sp = ((uint32_t)t->stack + STACK) & ~15u;
  live_tasks++;
  context_set(t);
  return run(t);
}
int32_t rt_callback(uint32_t event, uint32_t waitable, uint32_t code) {
  task *t = context_get();
  if (event != EVENT_NONE && event != EVENT_CANCEL && !deliver(t, waitable, code))
    return t->draining ? finish(t) : WAIT_ON(t->set);
  if (t->draining) return finish(t);
  if (event == EVENT_CANCEL) {
    t->cancelled = true;
    if (t->shield) start_grace(t);
    if (t->nops && !stopping(t)) return WAIT_ON(t->set);
  }
  return run(t);
}
#else
// Unit tests run natively, in a program with a single task that nobody cancels.
#include <stdint.h>
void rt_shield_enter(uint64_t grace_ms) { (void)grace_ms; }
void rt_shield_exit(void) {}
void rt_state_flag(uint32_t on) { (void)on; }
uint32_t rt_is_cancelled(void) { return 0; }
uint32_t rt_has_returned(void) { return 0; }
uint32_t rt_live_tasks(void) { return 0; }
uint32_t rt_live_ops(void) { return 0; }
void rt_block_enter(void) {}
void rt_block_exit(void) {}
uint32_t rt_note(void) { return 0; }
void rt_set_note(uint32_t n) { (void)n; }

// Everything else is on the way to the host. It links, so that tests can use code
// that calls the host somewhere, but it cannot run.
extern int puts(const char *);
extern int fflush(void *);
extern void abort(void);
void rt_no_host(void) {
  puts("This called the host, which only a component has. Run it on a server, or test the parts that do not.");
  fflush(0);
  abort();
}
#define NO_HOST(name) void name(void) { rt_no_host(); }
NO_HOST(rt_wait) NO_HOST(rt_wait_first) NO_HOST(rt_busy) NO_HOST(rt_alloc)
NO_HOST(rt_free) NO_HOST(rt_block) NO_HOST(rt_block_free) NO_HOST(rt_load)
NO_HOST(rt_store) NO_HOST(rt_get_u8) NO_HOST(rt_set_u8) NO_HOST(rt_get_u16)
NO_HOST(rt_set_u16) NO_HOST(rt_get_u32) NO_HOST(rt_set_u32) NO_HOST(rt_get_u64)
NO_HOST(rt_set_u64) NO_HOST(rt_get_i8) NO_HOST(rt_set_i8) NO_HOST(rt_get_i16)
NO_HOST(rt_set_i16) NO_HOST(rt_get_i32) NO_HOST(rt_set_i32) NO_HOST(rt_get_i64)
NO_HOST(rt_set_i64) NO_HOST(rt_get_f32) NO_HOST(rt_set_f32) NO_HOST(rt_get_f64)
NO_HOST(rt_set_f64) NO_HOST(rt_call_out) NO_HOST(rt_call_close) NO_HOST(rt_read_arm)
NO_HOST(rt_read_left) NO_HOST(rt_read_item) NO_HOST(rt_read_items) NO_HOST(rt_read_close)
NO_HOST(rt_read_whole) NO_HOST(rt_read_release) NO_HOST(rt_item_free) NO_HOST(rt_ended)
NO_HOST(rt_write_reserve) NO_HOST(rt_write_arm) NO_HOST(rt_write_sent)
NO_HOST(rt_write_flush) NO_HOST(rt_write_background) NO_HOST(rt_write_close)
#endif // __wasm__
