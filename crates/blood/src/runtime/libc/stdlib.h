// Blood bundles an allocator but no C headers for wasm32-unknown-unknown.
#pragma once
#include <stddef.h>
void *malloc(size_t);
void *realloc(void *, size_t);
void free(void *);
