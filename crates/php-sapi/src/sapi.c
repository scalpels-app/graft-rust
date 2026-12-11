/*
 * The parts of php-sapi that need PHP internals ext-php-rs doesn't bind:
 * worker mode (frankenphp_handle_request) and running a script as PHP's CLI.
 *
 * Adapted from FrankenPHP (https://github.com/php/frankenphp, MIT License,
 * Copyright (c) Kévin Dunglas), frankenphp.c and emulate_php_cli.c, which in
 * turn adapt php-src's main.c and sapi/cli/php_cli.c (PHP License).
 */
#include <php.h>
#include <SAPI.h>
#include <php_main.h>
#include <php_output.h>
#include <php_variables.h>
#include <Zend/zend_exceptions.h>
#include <ext/spl/spl_exceptions.h>
#include <ext/standard/file.h>
#include <ext/standard/php_fopen_wrappers.h>
#include <sapi/embed/php_embed.h>
#include <stdbool.h>
#include <stdio.h>
#include <string.h>

/* Implemented in Rust (src/worker.rs). */

/* Waits for the worker's next request and makes it the current one
 * (SG(server_context) and SG(request_info)): 1 when there is one, 0 when the
 * worker should stop (a request-less context is current then). */
extern int php_sapi_worker_next(void);
/* 1 on a worker thread, which runs a worker script. */
extern int php_sapi_is_worker(void);
/* Ends the current request: hands its status and headers to the server and
 * closes its body. */
extern void php_sapi_worker_finish(void);

/* The request that starts the worker script has no client; it ends when the
 * script first asks for a request. */
static __thread bool in_worker_script_request = false;

void php_sapi_worker_started(void) { in_worker_script_request = true; }

static const char *MODULES_TO_RELOAD[] = {"filter", "session", NULL};

static bool release_super_globals_once(void) {
  bool released = zend_hash_str_del(&EG(symbol_table), "_SESSION",
                                    sizeof("_SESSION") - 1) == SUCCESS;

  zend_auto_global *auto_global;
  zend_string *_env = ZSTR_KNOWN(ZEND_STR_AUTOGLOBAL_ENV);
  ZEND_HASH_MAP_FOREACH_PTR(CG(auto_globals), auto_global) {
    zval *value;
    if (auto_global->name == _env || !auto_global->auto_global_callback ||
        !(value = zend_hash_find(&EG(symbol_table), auto_global->name))) {
      continue;
    }
    zval *array = value;
    ZVAL_DEREF(array);
    if (Z_TYPE_P(array) == IS_ARRAY &&
        zend_hash_num_elements(Z_ARRVAL_P(array)) == 0) {
      continue;
    }
    zval garbage;
    ZVAL_COPY_VALUE(&garbage, value);
    ZVAL_EMPTY_ARRAY(value);
    zval_ptr_dtor(&garbage);
    released = true;
  }
  ZEND_HASH_FOREACH_END();

  return released;
}

/* Frees the last request's superglobals, so their destructors run before the
 * next request's output starts. A destructor may refill one. */
static void release_super_globals(void) {
  while (release_super_globals_once()) {
  }
}

/* Re-imports every superglobal but $_ENV for the new request, as
 * php_hash_environment() does. */
static void reset_super_globals(void) {
  zend_try {
    zval *files = &PG(http_globals)[TRACK_VARS_FILES];
    zval_ptr_dtor_nogc(files);
    memset(files, 0, sizeof(*files));
  }
  zend_end_try();

  zend_auto_global *auto_global;
  zend_string *_env = ZSTR_KNOWN(ZEND_STR_AUTOGLOBAL_ENV);
  zend_string *_server = ZSTR_KNOWN(ZEND_STR_AUTOGLOBAL_SERVER);
  ZEND_HASH_MAP_FOREACH_PTR(CG(auto_globals), auto_global) {
    if (auto_global->name == _env) {
      /* $_ENV outlives requests */
    } else if (auto_global->name == _server) {
      auto_global->armed = auto_global->auto_global_callback(auto_global->name);
    } else if (auto_global->jit) {
      if (auto_global->name == ZSTR_KNOWN(ZEND_STR_AUTOGLOBAL_REQUEST) &&
          zend_hash_exists(&EG(symbol_table), auto_global->name)) {
        auto_global->armed =
            auto_global->auto_global_callback(auto_global->name);
      }
    } else if (auto_global->auto_global_callback) {
      auto_global->armed = auto_global->auto_global_callback(auto_global->name);
    } else {
      auto_global->armed = 0;
    }
  }
  ZEND_HASH_FOREACH_END();
}

/* Mirrors php_stream_input_t from ext/standard/php_fopen_wrapper.c */
typedef struct {
  php_stream *body;
  zend_off_t position;
} stream_input;

/* sapi_deactivate() drops the request body stream without closing it; close
 * it unless the application still reads it through php://input. */
static void release_request_body(php_stream *request_body) {
  zend_resource *body_res = NULL;
  zend_resource *res;
  ZEND_HASH_FOREACH_PTR(&EG(regular_list), res) {
    if (res->type != php_file_le_stream()) {
      continue;
    }
    php_stream *stream = (php_stream *)res->ptr;
    if (stream == request_body) {
      body_res = res;
    } else if (stream->wrapper == &php_stream_php_wrapper &&
               strcmp(stream->ops->label, "Input") == 0 &&
               ((stream_input *)stream->abstract)->body == request_body) {
      return;
    }
  }
  ZEND_HASH_FOREACH_END();

  if (body_res != NULL) {
    zend_list_delete(body_res);
  }
}

/* Ends one request inside the worker script; adapted from
 * php_request_shutdown(). */
static void worker_request_shutdown(void) {
  zend_try { php_output_end_all(); }
  zend_end_try();

  const char **name;
  zend_module_entry *module;
  for (name = MODULES_TO_RELOAD; *name; name++) {
    if ((module = zend_hash_str_find_ptr(&module_registry, *name,
                                         strlen(*name))) &&
        module->request_shutdown_func) {
      module->request_shutdown_func(module->type, module->module_number);
    }
  }

  /* Sends the headers when the response had no body. */
  zend_try { php_output_deactivate(); }
  zend_end_try();

  php_stream *request_body = SG(request_info).request_body;
  zend_try { sapi_deactivate(); }
  zend_end_try();
#if PHP_VERSION_ID < 80600
  /* sapi_deactivate() frees these without clearing them before PHP 8.6 */
  SG(request_info).content_type_dup = NULL;
  SG(request_info).current_user = NULL;
  SG(request_info).current_user_length = 0;
#endif
  if (request_body != NULL) {
    release_request_body(request_body);
  }

  zend_set_memory_limit(PG(memory_limit));
}

/* Starts one request inside the worker script; adapted from
 * php_request_startup(). */
static int worker_request_startup(void) {
  int retval = SUCCESS;

  zval user_error_handler;
  ZVAL_COPY_VALUE(&user_error_handler, &EG(user_error_handler));
  ZVAL_UNDEF(&EG(user_error_handler));

  SG(sapi_headers).http_response_code = 200;

  zend_try {
    php_output_activate();
    PG(header_is_being_sent) = 0;
    PG(connection_status) = PHP_CONNECTION_NORMAL;

    sapi_activate();

    if (PG(expose_php)) {
      sapi_add_header(SAPI_PHP_VERSION_HEADER,
                      sizeof(SAPI_PHP_VERSION_HEADER) - 1, 1);
    }

#if PHP_VERSION_ID < 80600
    if (PG(output_handler) && PG(output_handler)[0]) {
      zval oh;
      ZVAL_STRING(&oh, PG(output_handler));
#else
    if (PG(output_handler) && ZSTR_LEN(PG(output_handler))) {
      zval oh;
      ZVAL_STR(&oh, zend_string_dup(PG(output_handler), false));
#endif
      php_output_start_user(&oh, 0, PHP_OUTPUT_HANDLER_STDFLAGS);
      zval_ptr_dtor(&oh);
    } else if (PG(output_buffering)) {
      php_output_start_user(NULL,
                            PG(output_buffering) > 1 ? PG(output_buffering) : 0,
                            PHP_OUTPUT_HANDLER_STDFLAGS);
    } else if (PG(implicit_flush)) {
      php_output_set_implicit_flush(1);
    }

    reset_super_globals();

    const char **name;
    zend_module_entry *module;
    for (name = MODULES_TO_RELOAD; *name; name++) {
      if ((module = zend_hash_str_find_ptr(&module_registry, *name,
                                           strlen(*name))) &&
          module->request_startup_func) {
        module->request_startup_func(module->type, module->module_number);
      }
    }
  }
  zend_catch { retval = FAILURE; }
  zend_end_try();

  ZVAL_COPY_VALUE(&EG(user_error_handler), &user_error_handler);

  return retval;
}

/* {{{ frankenphp_handle_request(callable $callback): bool
 * Waits for a request, makes it the current one, and calls $callback to
 * serve it. Returns false when the worker should stop. Named as in
 * FrankenPHP, so Laravel Octane's frankenphp-worker.php runs unchanged. */
PHP_FUNCTION(frankenphp_handle_request) {
  zend_fcall_info fci;
  zend_fcall_info_cache fcc;

  ZEND_PARSE_PARAMETERS_START(1, 1)
  Z_PARAM_FUNC(fci, fcc)
  ZEND_PARSE_PARAMETERS_END();

  if (!php_sapi_is_worker()) {
    zend_throw_exception(
        spl_ce_RuntimeException,
        "frankenphp_handle_request() called while not in worker mode", 0);
    RETURN_THROWS();
  }

  release_super_globals();
  if (EG(exception)) {
    RETURN_THROWS();
  }

  if (in_worker_script_request) {
    in_worker_script_request = false;
    worker_request_shutdown();
  }

  int next = php_sapi_worker_next();

  /* Startup also runs when stopping, so sapi_activate() and sapi_deactivate()
   * stay balanced for the code after the worker loop. */
  if (worker_request_startup() == FAILURE) {
    zend_bailout();
  }
  if (next == 0) {
    RETURN_FALSE;
  }

  zval retval = {0};
  fci.size = sizeof fci;
  fci.retval = &retval;
  fci.params = NULL;
  fci.param_count = 0;
  if (zend_call_function(&fci, &fcc) == SUCCESS) {
    zval_ptr_dtor(&retval);
  }

  if (EG(exception)) {
    if (!zend_is_unwind_exit(EG(exception)) &&
        !zend_is_graceful_exit(EG(exception))) {
      zend_exception_error(EG(exception), E_ERROR);
    } else {
      /* exit() ends the worker script */
      zend_bailout();
    }
  }

  worker_request_shutdown();
  php_sapi_worker_finish();

  RETURN_TRUE;
}
/* }}} */

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_frankenphp_handle_request, 0,
                                        1, _IS_BOOL, 0)
ZEND_ARG_TYPE_INFO(0, callback, IS_CALLABLE, 0)
ZEND_END_ARG_INFO()

static const zend_function_entry php_sapi_functions[] = {
    ZEND_FE(frankenphp_handle_request, arginfo_frankenphp_handle_request)
        ZEND_FE_END};

static zend_module_entry php_sapi_module_entry = {
    STANDARD_MODULE_HEADER,
    "php-sapi",
    php_sapi_functions,
    NULL,
    NULL,
    NULL,
    NULL,
    NULL,
    "0.1.0",
    STANDARD_MODULE_PROPERTIES};

/* The module with php-sapi's PHP functions, for php_module_startup(). */
zend_module_entry *php_sapi_module(void) { return &php_sapi_module_entry; }

/* ---- CLI ---------------------------------------------------------------- */

static char *cli_script;
static char *cli_executable;
static int (*embed_startup)(sapi_module_struct *sapi_module) = NULL;

static int cli_startup(sapi_module_struct *sapi_module) {
  sapi_module->executable_location = cli_executable;
  return embed_startup(sapi_module);
}

static void register_filtered(const char *key, char **val, size_t *val_len,
                              zval *track_vars_array) {
  if (sapi_module.input_filter(PARSE_SERVER, key, val, *val_len, val_len)) {
    php_register_variable_safe(key, *val, *val_len, track_vars_array);
  }
}

static void cli_register_variables(zval *track_vars_array) {
  size_t len = strlen(cli_script);
  char *docroot = "";

  php_import_environment_variables(track_vars_array);
  register_filtered("PHP_SELF", &cli_script, &len, track_vars_array);
  register_filtered("SCRIPT_NAME", &cli_script, &len, track_vars_array);
  register_filtered("SCRIPT_FILENAME", &cli_script, &len, track_vars_array);
  register_filtered("PATH_TRANSLATED", &cli_script, &len, track_vars_array);
  len = 0U;
  register_filtered("DOCUMENT_ROOT", &docroot, &len, track_vars_array);
}

static php_stream *open_standard_stream(const char *path, const char *mode,
                                        FILE *file) {
  php_stream *stream = php_stream_open_wrapper(path, mode, 0, NULL);
  php_socket_t fd;
  if (stream &&
      php_stream_cast(stream, PHP_STREAM_AS_FD_FOR_SELECT, (void **)&fd, 0) ==
          SUCCESS &&
      fd == (php_socket_t)fileno(file)) {
    stream->flags |= PHP_STREAM_FLAG_NO_CLOSE;
  }
  return stream;
}

/* Defines STDIN, STDOUT and STDERR, as the CLI SAPI does. */
static void register_file_handles(void) {
  php_stream *s_in = open_standard_stream("php://stdin", "rb", stdin);
  php_stream *s_out = open_standard_stream("php://stdout", "wb", stdout);
  php_stream *s_err = open_standard_stream("php://stderr", "wb", stderr);
  if (s_in == NULL || s_out == NULL || s_err == NULL) {
    if (s_in)
      php_stream_close(s_in);
    if (s_out)
      php_stream_close(s_out);
    if (s_err)
      php_stream_close(s_err);
    return;
  }

  zend_constant ic, oc, ec;
  php_stream_to_zval(s_in, &ic.value);
  php_stream_to_zval(s_out, &oc.value);
  php_stream_to_zval(s_err, &ec.value);

  ZEND_CONSTANT_SET_FLAGS(&ic, CONST_CS, 0);
  ic.name = zend_string_init_interned("STDIN", sizeof("STDIN") - 1, 0);
  zend_register_constant(&ic);
  ZEND_CONSTANT_SET_FLAGS(&oc, CONST_CS, 0);
  oc.name = zend_string_init_interned("STDOUT", sizeof("STDOUT") - 1, 0);
  zend_register_constant(&oc);
  ZEND_CONSTANT_SET_FLAGS(&ec, CONST_CS, 0);
  ec.name = zend_string_init_interned("STDERR", sizeof("STDERR") - 1, 0);
  zend_register_constant(&ec);
}

/* Runs a script as `php script args...` would, with PHP's embed SAPI named
 * "cli", and returns its exit status. PHP reads php.ini from PHPRC; the embed
 * SAPI sets its own INI entries. argv[0] is the executable, argv[1] the
 * script. Call it at most once per process, before anything else starts PHP. */
int php_sapi_cli(int argc, char **argv) {
  if (argc < 2) {
    return 1;
  }
  cli_executable = argv[0];
  cli_script = argv[1];

  php_embed_module.name = "cli";
  php_embed_module.pretty_name = "PHP CLI embedded in php-sapi";
  php_embed_module.register_server_variables = cli_register_variables;
  php_embed_module.phpinfo_as_text = 1;
  embed_startup = php_embed_module.startup;
  php_embed_module.startup = cli_startup;

  /* The script is $argv[0], as with the CLI. */
  php_embed_init(argc - 1, argv + 1);
  register_file_handles();

  zend_first_try {
    zend_file_handle file_handle;
    zend_stream_init_filename(&file_handle, cli_script);
    CG(skip_shebang) = 1;
    php_execute_script(&file_handle);
  }
  zend_end_try();

  int status = EG(exit_status);
  php_embed_shutdown();
  return status;
}
