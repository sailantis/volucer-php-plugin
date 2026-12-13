/*
 * A PHP extension that builds cleanly and refuses to load, on purpose.
 *
 * # Why this exists rather than "use a real extension from another PHP version"
 *
 * The check under test is "the host declared `extension=X` and X did not load, so refuse the start".
 * The most convincing way to produce that is a genuine module-API mismatch, and the first attempt
 * scanned a developer's machine for an extension built against a different PHP. That worked locally
 * and was untestable everywhere else: it needs a second PHP tree, with headers, on the machine -- so on
 * a CI runner it either skipped (and a skip that reports `ok` is the exact defect this repository keeps
 * finding) or asserted nothing.
 *
 * A fixture is deterministic, needs nothing but the SDK the suite already requires, and exercises the
 * *same* branch: PHP compares `module_entry->zend_api` against its own `ZEND_MODULE_API_NO`, and this
 * file declares a different one. `ext/standard/dl.c` is the code:
 *
 *     if (module_entry->zend_api != ZEND_MODULE_API_NO) {
 *         php_error_docref(NULL, error_type,
 *             "%s: Unable to initialize module\n"
 *             "Module compiled with module API=%d\n" ...);
 *
 * # What it must NOT break
 *
 * The build must succeed and the DLL must be a valid dynamic library. PHP has to get far enough to
 * read the module entry and compare the number, because a file that fails earlier would test the
 * "missing file" path instead and this fixture would prove nothing.
 */

#ifdef HAVE_CONFIG_H
#  include "config.h"
#endif

#include "php.h"
#include "ext/standard/info.h"

/* A module API that no PHP release will ever use.
 *
 * `ZEND_MODULE_API_NO` is a date (`20250925`); this is deliberately not one, so the fixture cannot
 * accidentally become correct if the engine is upgraded. `USING_ZTS` and `ZEND_DEBUG` stay real: PHP
 * checks those independently, and a wrong value there would fail at a different point with a
 * different message, which would make the assertion about the message misleading. */
#define VOLUCER_MISMATCH_API_NO 1u

PHP_FUNCTION(volucer_mismatch_never) {
    ZEND_PARSE_PARAMETERS_NONE();
    RETURN_NULL();
}

static const zend_function_entry volucer_mismatch_functions[] = {
    PHP_FE(volucer_mismatch_never, NULL)
    PHP_FE_END
};

zend_module_entry volucer_mismatch_module_entry = {
    /* `STANDARD_MODULE_HEADER` expands to exactly this with the real API number in it, so writing it
     * out is what lets one byte of it be wrong. Everything else is unchanged. */
    sizeof(zend_module_entry),
    VOLUCER_MISMATCH_API_NO, /* zend_api -- the one PHP refuses */
    ZEND_DEBUG,
    USING_ZTS,
    NULL, /* ini_entry */
    NULL, /* deps */
    "volucer_mismatch",
    volucer_mismatch_functions,
    NULL, /* MINIT */
    NULL, /* MSHUTDOWN */
    NULL, /* RINIT */
    NULL, /* RSHUTDOWN */
    NULL, /* MINFO */
    "0.1.0",
    STANDARD_MODULE_PROPERTIES
};

#ifdef COMPILE_DL_VOLUCER_MISMATCH
ZEND_GET_MODULE(volucer_mismatch)
#endif
