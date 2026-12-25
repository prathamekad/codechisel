#ifndef CODECHISEL_WASM_TIME_H_
#define CODECHISEL_WASM_TIME_H_

// Tree-sitter only reads clock() for parse timeouts, which the playground never sets.
typedef long clock_t;
#define CLOCKS_PER_SEC 1000000L

clock_t clock(void);

#endif // CODECHISEL_WASM_TIME_H_
