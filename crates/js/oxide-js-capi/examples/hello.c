/* Embeds oxide-js from C: evaluate a script, call a C function from
 * JavaScript, and stop a runaway script with a step budget.
 * Prints "ok" and exits with 0 on success. */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "oxide_js.h"

/* Native function: returns the number of characters in its JSON arguments. */
static int args_length(void *user_data, const char *args_json, char **result_json) {
    char buf[32];
    int *calls = (int *)user_data;
    *calls += 1;
    snprintf(buf, sizeof buf, "%u", (unsigned)strlen(args_json));
    *result_json = oxjs_string_new(buf);
    return OXJS_OK;
}

static int eval_expect(OxjsRuntime *rt, const char *src, int code, const char *expected) {
    char *out = NULL;
    int got = oxjs_eval(rt, src, strlen(src), &out);
    int ok = got == code && out != NULL && (expected == NULL || strcmp(out, expected) == 0);
    if (!ok) {
        fprintf(stderr, "eval(%s) = %d '%s', expected %d '%s'\n", src, got, out ? out : "(null)", code,
                expected ? expected : "*");
    }
    oxjs_string_free(out);
    return ok;
}

int main(void) {
    int calls = 0;
    int ok = 1;
    OxjsRuntime *rt = oxjs_runtime_new();
    if (rt == NULL) {
        return 1;
    }
    ok &= eval_expect(rt, "[1, 2, 3].map(x => x * 2).join('-')", OXJS_OK, "2-4-6");
    ok &= oxjs_register_function(rt, "argsLength", args_length, &calls) == OXJS_OK;
    ok &= eval_expect(rt, "argsLength('ab', 1)", OXJS_OK, "8"); /* ["ab",1] */
    ok &= calls == 1;
    ok &= eval_expect(rt, "JSON.parse('{').x", OXJS_ERROR, NULL);
    oxjs_set_step_limit(rt, 100000);
    ok &= eval_expect(rt, "while (true) {}", OXJS_HALTED, NULL);
    oxjs_runtime_free(rt);
    printf("%s (oxide-js %s)\n", ok ? "ok" : "FAILED", oxjs_version());
    return ok ? 0 : 1;
}
