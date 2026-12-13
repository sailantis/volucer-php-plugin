/*
 * A PHP extension whose only purpose is to prove what this host does when an extension misbehaves.
 *
 * The claim under test is documented in the README and is deliberately blunt: an embedded engine is
 * `mod_php`-like, so a native extension's abort or fault takes the whole process down, and a
 * `longjmp` inside extension code defeats the engine's own bailout. Those are properties of the design
 * rather than defects, and until this file existed nothing checked them -- so the claim was prose with
 * no way to notice if it quietly stopped being true.
 *
 * Every function is opt-in and none runs as a side effect: the test loads this extension and calls
 * exactly one function, so what a crash proves stays unambiguous.
 *
 * Behaviours, each keyed to a documented sentence:
 *
 *   volucer_probe_ok()        returns a string; proves the fixture loaded and is callable.
 *   volucer_probe_abort()     calls abort(). The process dies with SIGABRT / 0xC0000409.
 *   volucer_probe_fault()     writes through a null pointer. SIGSEGV / 0xC0000005.
 *   volucer_probe_longjmp()   longjmps to a jump buffer it never set. Undefined, and the point is that
 *                             it is *not* turned into a catchable Zend bailout.
 *   volucer_probe_leak()      allocates through the engine allocator and never frees, to show what
 *                             request shutdown does with memory an extension forgot.
 *
 * This is a test fixture. It is never installed, never packaged, and never loaded by anything but the
 * suite in `tests/extension_crash.rs`.
 */

#ifdef HAVE_CONFIG_H
#  include "config.h"
#endif

#include "php.h"
#include "ext/standard/info.h"

#include <setjmp.h>
#include <stdlib.h>
#include <string.h>

/* PHP 8 exposes functions and their arginfo through separate tables. Declaring the arginfo by hand is
 * what keeps this file compiling against every 8.x tree rather than only the one it was written on. */
ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_volucer_probe_ok, 0, 0, IS_STRING, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_volucer_probe_null, 0, 0, IS_VOID, 0)
ZEND_END_ARG_INFO()

PHP_FUNCTION(volucer_probe_ok) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_STRING("extension is live");
}

PHP_FUNCTION(volucer_probe_abort) {
    ZEND_PARSE_PARAMETERS_NONE();
    /* Not `zend_error(E_ERROR, ...)`: that is a catchable bailout, and the whole point of this fixture
     * is the difference between a bailout and a real signal. */
    abort();
}

PHP_FUNCTION(volucer_probe_fault) {
    ZEND_PARSE_PARAMETERS_NONE();
    volatile int *nowhere = (volatile int *)0;
    *nowhere = 1;
    /* Unreachable, and written so the compiler cannot remove the store above. */
    RETURN_NULL();
}

PHP_FUNCTION(volucer_probe_longjmp) {
    ZEND_PARSE_PARAMETERS_NONE();
    /* A jump buffer that was never `setjmp`ed. Undefined behaviour on purpose: the documented
     * consequence is that the engine's bailout does not catch it, so the process dies instead of the
     * request returning a 500. Asserting that is the point. */
    jmp_buf nowhere;
    memset(&nowhere, 0, sizeof(nowhere));
    longjmp(nowhere, 1);
    RETURN_NULL();
}

PHP_FUNCTION(volucer_probe_leak) {
    ZEND_PARSE_PARAMETERS_NONE();
    /* Engine-allocated and never freed by the extension. Request shutdown is expected to reclaim it;
     * if it does not, the host leaks on every request, which is worth knowing. */
    void *block = emalloc(1024 * 1024);
    memset(block, 0xA5, 1024 * 1024);
    RETURN_LONG(1024 * 1024);
}

static const zend_function_entry volucer_probe_functions[] = {
    PHP_FE(volucer_probe_ok, arginfo_volucer_probe_ok)
    PHP_FE(volucer_probe_abort, arginfo_volucer_probe_null)
    PHP_FE(volucer_probe_fault, arginfo_volucer_probe_null)
    PHP_FE(volucer_probe_longjmp, arginfo_volucer_probe_null)
    PHP_FE(volucer_probe_leak, arginfo_volucer_probe_null)
    PHP_FE_END
};

PHP_MINFO_FUNCTION(volucer_probe) {
    php_info_print_table_start();
    php_info_print_table_row(2, "volucer_probe", "enabled");
    php_info_print_table_end();
}

zend_module_entry volucer_probe_module_entry = {
    STANDARD_MODULE_HEADER,
    "volucer_probe",
    volucer_probe_functions,
    NULL, /* MINIT */
    NULL, /* MSHUTDOWN */
    NULL, /* RINIT */
    NULL, /* RSHUTDOWN */
    PHP_MINFO(volucer_probe),
    "0.1.0",
    STANDARD_MODULE_PROPERTIES
};

#ifdef COMPILE_DL_VOLUCER_PROBE
ZEND_GET_MODULE(volucer_probe)
#endif
