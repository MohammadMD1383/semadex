//! What PHP's own functions do with data from outside: where it comes in, where it does harm, and
//! what makes it harmless.

/// What tainted data can do. A value has a bit for each that it is still dangerous for.
pub type Harm = u16;

pub const SQL: Harm = 1;
pub const HTML: Harm = 1 << 1;
pub const SHELL: Harm = 1 << 2;
pub const CODE: Harm = 1 << 3;
pub const FILE: Harm = 1 << 4;
pub const URL: Harm = 1 << 5;
pub const REDIRECT: Harm = 1 << 6;
pub const OBJECT: Harm = 1 << 7;
pub const QUERY: Harm = 1 << 8;
pub const ALL: Harm = u16::MAX;

/// The word for `--only`, and what to call it.
pub const HARMS: [(Harm, &str, &str); 9] = [
    (SQL, "sql", "SQL injection"),
    (HTML, "html", "cross-site scripting"),
    (SHELL, "shell", "command injection"),
    (CODE, "code", "code execution"),
    (FILE, "file", "file of the visitor's choice"),
    (URL, "url", "request to a server of the visitor's choice"),
    (REDIRECT, "redirect", "redirect to anywhere"),
    (OBJECT, "object", "object injection"),
    (QUERY, "query", "LDAP or XPath injection"),
];

/// What a call must not be given: the number of the argument, and what follows.
pub fn harm_of_function(name: &str) -> &'static [(usize, Harm)] {
    match name {
        "mysql_query" | "mysql_unbuffered_query" | "sqlite_query" | "sqlite_exec" => &[(0, SQL)],
        "mysqli_query" | "mysqli_multi_query" | "mysqli_real_query" | "mysqli_prepare" | "mysqli_execute_query" | "mysql_db_query" => &[(1, SQL)],
        "pg_query" | "pg_query_params" => &[(0, SQL), (1, SQL)],
        "pg_send_query" | "pg_send_query_params" | "sqlsrv_query" | "sqlsrv_prepare" | "odbc_exec" | "odbc_prepare" | "oci_parse" | "db2_exec" | "db2_prepare" => &[(1, SQL)],
        "pg_prepare" | "pg_send_prepare" => &[(1, SQL), (2, SQL)],
        "print_r" | "var_dump" | "vprintf" => &[(0, HTML)],
        "exec" | "shell_exec" | "system" | "passthru" | "popen" | "proc_open" => &[(0, SHELL)],
        "pcntl_exec" => &[(0, SHELL)],
        "mail" => &[(4, SHELL)],
        "assert" | "call_user_func" | "call_user_func_array" | "register_shutdown_function" | "spl_autoload_register" => &[(0, CODE)],
        "create_function" => &[(0, CODE), (1, CODE)],
        "fopen" | "file_get_contents" | "file" | "readfile" | "file_put_contents" | "unlink" | "rmdir" | "mkdir" | "opendir" | "scandir" | "dir" | "glob"
        | "parse_ini_file" | "highlight_file" | "show_source" | "php_strip_whitespace" | "simplexml_load_file" | "touch" | "chmod" | "chown" | "tempnam"
        | "gzopen" | "gzfile" | "readgzfile" | "imagecreatefromgif" | "imagecreatefromjpeg" | "imagecreatefrompng" => &[(0, FILE)],
        "rename" | "copy" | "symlink" | "link" => &[(0, FILE), (1, FILE)],
        "move_uploaded_file" => &[(1, FILE)],
        "curl_init" | "get_headers" | "fsockopen" | "pfsockopen" | "stream_socket_client" => &[(0, URL)],
        "wp_redirect" => &[(0, REDIRECT)],
        "unserialize" => &[(0, OBJECT)],
        "ldap_search" | "ldap_list" | "ldap_read" => &[(2, QUERY)],
        _ => &[],
    }
}

/// The same for a method; `class` and `name` in lower case.
pub fn harm_of_method(class: &str, name: &str) -> &'static [(usize, Harm)] {
    match (class, name) {
        ("mysqli", "query" | "multi_query" | "real_query" | "prepare" | "execute_query" | "send_query") => &[(0, SQL)],
        ("pdo", "query" | "exec" | "prepare") => &[(0, SQL)],
        ("sqlite3", "query" | "exec" | "prepare" | "querysingle") => &[(0, SQL)],
        (
            "doctrine\\dbal\\connection",
            "query" | "exec" | "prepare" | "executequery" | "executestatement" | "executeupdate" | "fetchassociative" | "fetchnumeric" | "fetchone" | "fetchallassociative"
            | "fetchallnumeric" | "fetchallkeyvalue" | "fetchfirstcolumn" | "fetchassoc" | "fetcharray" | "fetchcolumn" | "fetchall" | "iterateassociative",
        ) => &[(0, SQL)],
        ("domxpath", "query" | "evaluate") => &[(0, QUERY)],
        ("simplexmlelement", "xpath") => &[(0, QUERY)],
        ("splfileobject", "__construct") => &[(0, FILE)],
        ("ziparchive", "open" | "extractto") => &[(0, FILE)],
        _ => &[],
    }
}

/// For what the result of a function is no longer dangerous. `None` where nothing is known, so that
/// what goes in comes out.
pub fn cleans(name: &str) -> Option<Harm> {
    Some(match name {
        "intval" | "floatval" | "doubleval" | "boolval" | "md5" | "sha1" | "md5_file" | "sha1_file" | "hash" | "hash_hmac" | "hash_file" | "bin2hex" | "base64_encode"
        | "uniqid" | "date" | "gmdate" | "number_format" | "password_hash" | "crypt" | "dechex" | "decbin" | "decoct" | "base_convert" | "round" | "ceil" | "floor" | "abs"
        | "max_int" | "ord" | "chr" | "gettype" | "get_class" | "get_debug_type" | "crc32" | "absint" | "sanitize_key" | "sanitize_html_class" | "money_format"
        | "random_bytes" | "session_id" | "spl_object_hash" | "openssl_encrypt" | "array_sum" | "array_product" | "array_fill" | "range" | "gettimeofday"
        | "tempnam" | "tmpfile" | "file_get_contents" | "file" | "fread" | "fgets" | "getenv" | "ini_get" | "constant" => ALL,
        "htmlspecialchars" | "htmlentities" | "strip_tags" | "json_encode" | "highlight_string" | "esc_html" | "esc_attr" | "esc_js" | "esc_textarea" | "esc_xml"
        | "wp_kses" | "wp_kses_post" | "wp_kses_data" | "wp_strip_all_tags" | "sanitize_text_field" | "sanitize_textarea_field" | "wp_json_encode"
        | "esc_html__" | "esc_attr__" => HTML,
        "sanitize_title" | "sanitize_email" | "sanitize_user" | "sanitize_file_name" | "sanitize_hex_color" => ALL,
        "esc_url" | "esc_url_raw" | "sanitize_url" => HTML,
        "mysql_real_escape_string" | "mysqli_real_escape_string" | "mysqli_escape_string" | "mysql_escape_string" | "addslashes" | "pg_escape_string" | "pg_escape_literal"
        | "pg_escape_identifier" | "sqlite_escape_string" | "db2_escape_string" | "esc_sql" => SQL,
        "escapeshellarg" | "escapeshellcmd" => SHELL,
        "urlencode" | "rawurlencode" | "http_build_query" => ALL & !CODE,
        "basename" => FILE,
        "ldap_escape" => QUERY,
        "wp_validate_redirect" => REDIRECT,
        _ => return None,
    })
}

pub fn method_cleans(class: &str, name: &str) -> Option<Harm> {
    match (class, name) {
        ("mysqli", "real_escape_string" | "escape_string") | ("pdo", "quote") | ("sqlite3", "escapestring") => Some(SQL),
        ("doctrine\\dbal\\connection", "quote" | "quoteidentifier" | "quotesingleidentifier") => Some(SQL),
        _ => None,
    }
}

/// Functions that say whether the given argument is one of a few values or of a harmless form.
pub fn checks(name: &str) -> Option<usize> {
    match name {
        "is_numeric" | "is_int" | "is_integer" | "is_long" | "is_float" | "is_double" | "is_bool" | "is_null" | "ctype_digit" | "ctype_alnum" | "ctype_alpha" | "ctype_xdigit"
        | "ctype_lower" | "ctype_upper" | "in_array" | "array_key_exists" | "key_exists" | "filter_var" | "checkdate" | "class_exists" | "function_exists"
        | "is_uploaded_file" | "hash_equals" | "enum_exists" => Some(0),
        "method_exists" | "hash" => Some(1),
        _ => None,
    }
}

/// Whether the visitor decides what `$_SERVER` has under this key.
pub fn server_key_is_open(key: &str) -> bool {
    (key.starts_with("HTTP_") && key != "HTTPS")
        || matches!(key, "REQUEST_URI" | "QUERY_STRING" | "PHP_SELF" | "PATH_INFO" | "PATH_TRANSLATED" | "ORIG_PATH_INFO" | "PHP_AUTH_USER" | "PHP_AUTH_PW" | "CONTENT_TYPE")
}

/// What a visitor can't do with such a key.
pub fn server_key_is_harmless(key: &str) -> Harm {
    match key {
        // Servers refuse a host with a slash or a space in it, and nobody can make another visitor send a wrong one.
        "HTTP_HOST" => FILE | SHELL | CODE | REDIRECT,
        // They start with a slash.
        "REQUEST_URI" | "PHP_SELF" | "PATH_INFO" | "ORIG_PATH_INFO" => REDIRECT | URL,
        _ => 0,
    }
}

/// Methods of requests as PSR-7 describes them.
pub fn method_gives(class: &str, name: &str) -> bool {
    class == "psr\\http\\message\\serverrequestinterface" && matches!(name, "getqueryparams" | "getparsedbody" | "getcookieparams")
        || class == "psr\\http\\message\\messageinterface" && matches!(name, "getheader" | "getheaderline" | "getheaders")
}

pub fn function_gives(name: &str) -> bool {
    matches!(name, "getallheaders" | "apache_request_headers")
}
