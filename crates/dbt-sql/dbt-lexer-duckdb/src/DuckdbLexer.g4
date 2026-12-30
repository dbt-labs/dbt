/*
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

/*
 * This is dbt's Antlr grammar file for Duckdb SQL.
 *
 * NOTE: This file is currently released as a public preview *only* -- it is a
 * read-only mirror of our internal grammar file, and is subject to change.
 * Please do NOT submit PRs against this file as we are currently unable to
 * accept them. We are actively working on the necessary infrastructures to
 * accept contributions to this file in the future.
 *
 */

lexer grammar DuckdbLexer;

options {caseInsensitive = true;}

// Punctuation tokens that parser rules refer to as literals, for example '=>'.
// Keep these rules before all other lexer rules. ANTLR selects the first rule
// when two rules match input of the same length. In the old combined grammar,
// these literals were implicit tokens, and ANTLR put them first.
FAT_ARROW: '=>';
LBRACE: '{';
RBRACE: '}';
LBRACE_MINUS: '{-';
MINUS_RBRACE: '-}';
DOUBLE_COLON: '::';
OUTER_JOIN_OPERATOR: '(+)';
DOUBLE_DOLLAR: '$$';
COLON_EQUALS: ':=';

// Lexical tokens for keywords.
// Each token must have exactly one alternative, which is a string literal.
// (The literal can differ from the token name, e.g. SKIP_KW: 'SKIP'.)
// For each dialect, a given token may appear in only one of nonReserved or strictNonReserved;
// the remaining tokens are considered by code generation to be reserved SQL keywords.
// If needed, a dialect can define reservedKeywords, which then must contain all the reserved keywords.

ABORT: 'ABORT';
ABSENT: 'ABSENT';
ADD: 'ADD';
ADMIN: 'ADMIN';
AFTER: 'AFTER';
ALL: 'ALL';
ALTER: 'ALTER';
ANALYZE: 'ANALYZE';
AND: 'AND';
ANTI: 'ANTI';
ANY: 'ANY';
ARRAY: 'ARRAY';
AS: 'AS';
ASC: 'ASC';
ASOF: 'ASOF';
AT: 'AT';
ATTACH: 'ATTACH';
AUTHORIZATION: 'AUTHORIZATION';
AUTO: 'AUTO';
BEGIN: 'BEGIN';
BERNOULLI: 'BERNOULLI';
BETWEEN: 'BETWEEN';
BINARY: 'BINARY';
BINDING: 'BINDING';
BLOCK: 'BLOCK';
BOTH: 'BOTH';
BY: 'BY';
BZIP2: 'BZIP2';
CALL: 'CALL';
CANCEL: 'CANCEL';
CASCADE: 'CASCADE';
CASE: 'CASE';
CASE_SENSITIVE: 'CASE_SENSITIVE';
CASE_INSENSITIVE: 'CASE_INSENSITIVE';
CAST: 'CAST';
CATALOGS: 'CATALOGS';
CHARACTER: 'CHARACTER';
CLONE: 'CLONE';
CLOSE: 'CLOSE';
CLUSTER: 'CLUSTER';
COLLATE: 'COLLATE';
COLUMN: 'COLUMN';
COLUMNS: 'COLUMNS';
COMMA: ',';
COMMENT: 'COMMENT';
COMMIT: 'COMMIT';
COMMITTED: 'COMMITTED';
COMPOUND: 'COMPOUND';
COMPRESSION: 'COMPRESSION';
CONDITIONAL: 'CONDITIONAL';
CONNECT: 'CONNECT';
CONNECTION: 'CONNECTION';
CONSTRAINT: 'CONSTRAINT';
CONVERT: 'CONVERT';
COPARTITION: 'COPARTITION';
COPY: 'COPY';
COUNT: 'COUNT';
CREATE: 'CREATE';
CROSS: 'CROSS';
CUBE: 'CUBE';
CURRENT: 'CURRENT';
DATA: 'DATA';
DATABASE: 'DATABASE';
DATE: 'DATE';
DAY: 'DAY';
DAYS: 'DAYS';
DEALLOCATE: 'DEALLOCATE';
DECLARE: 'DECLARE';
DEFAULT: 'DEFAULT';
DEFAULTS: 'DEFAULTS';
DEFINE: 'DEFINE';
DEFINER: 'DEFINER';
DELETE: 'DELETE';
DELIMITED: 'DELIMITED';
DELIMITER: 'DELIMITER';
DENY: 'DENY';
DESC: 'DESC';
DESCRIBE: 'DESCRIBE';
DESCRIPTOR: 'DESCRIPTOR';
DISTINCT: 'DISTINCT';
DETACH: 'DETACH';
DOUBLE: 'DOUBLE';
DROP: 'DROP';
ELSE: 'ELSE';
EMPTY: 'EMPTY';
ENCODING: 'ENCODING';
END: 'END';
ERROR: 'ERROR';
ESCAPE: 'ESCAPE';
EVEN: 'EVEN';
EXCEPT: 'EXCEPT';
EXCLUDE: 'EXCLUDE';
EXCLUDING: 'EXCLUDING';
EXECUTE: 'EXECUTE';
EXISTS: 'EXISTS';
EXPLAIN: 'EXPLAIN';
EXTERNAL: 'EXTERNAL';
EXTRACT: 'EXTRACT';
FALSE: 'FALSE';
FETCH: 'FETCH';
FIELDS: 'FIELDS';
FILTER: 'FILTER';
FINAL: 'FINAL';
FIRST: 'FIRST';
FIRST_VALUE: 'FIRST_VALUE';
FOLLOWING: 'FOLLOWING';
FOR: 'FOR';
FOREIGN: 'FOREIGN';
FORMAT: 'FORMAT';
FROM: 'FROM';
FULL: 'FULL';
FUNCTION: 'FUNCTION';
FUNCTIONS: 'FUNCTIONS';
GENERATED: 'GENERATED';
GRACE: 'GRACE';
GRANT: 'GRANT';
GRANTED: 'GRANTED';
GRANTS: 'GRANTS';
GRAPHVIZ: 'GRAPHVIZ';
GLOB: 'GLOB';
GROUP: 'GROUP';
GROUPING: 'GROUPING';
GROUPS: 'GROUPS';
GZIP: 'GZIP';
HAVING: 'HAVING';
HEADER: 'HEADER';
HOUR: 'HOUR';
HOURS: 'HOURS';
IDENTITY: 'IDENTITY';
IF: 'IF';
IGNORE: 'IGNORE';
IMMUTABLE: 'IMMUTABLE';
IN: 'IN';
INCLUDE: 'INCLUDE';
INCLUDING: 'INCLUDING';
INITIAL: 'INITIAL';
INNER: 'INNER';
INPUT: 'INPUT';
INPUTFORMAT: 'INPUTFORMAT';
INOUT: 'INOUT';
INSERT: 'INSERT';
INTERSECT: 'INTERSECT';
INTERVAL: 'INTERVAL';
INTO: 'INTO';
INVOKER: 'INVOKER';
IO: 'IO';
IS: 'IS';
ISOLATION: 'ISOLATION';
ISNULL: 'ISNULL';
ILIKE: 'ILIKE';
JOIN: 'JOIN';
JSON: 'JSON';
JSON_ARRAY: 'JSON_ARRAY';
JSON_EXISTS: 'JSON_EXISTS';
JSON_OBJECT: 'JSON_OBJECT';
JSON_QUERY: 'JSON_QUERY';
JSON_VALUE: 'JSON_VALUE';
KEEP: 'KEEP';
KEY: 'KEY';
KEYS: 'KEYS';
LAG: 'LAG';
LAMBDA: 'LAMBDA';
LANGUAGE: 'LANGUAGE';
LAST: 'LAST';
LAST_VALUE: 'LAST_VALUE';
LATERAL: 'LATERAL';
LEADING: 'LEADING';
LEFT: 'LEFT';
LEVEL: 'LEVEL';
LIKE: 'LIKE';
LIMIT: 'LIMIT';
LINES: 'LINES';
LISTAGG: 'LISTAGG';
LISTAGGDISTINCT: 'LISTAGGDISTINCT';
LOCAL: 'LOCAL';
LOCK: 'LOCK';
LOGICAL: 'LOGICAL';
M: 'M';
MACRO: 'MACRO';
MAP: 'MAP';
MATCH: 'MATCH';
MATCHED: 'MATCHED';
MATCHES: 'MATCHES';
MATCH_RECOGNIZE: 'MATCH_RECOGNIZE';
MATERIALIZED: 'MATERIALIZED';
MAX: 'MAX';
MEASURES: 'MEASURES';
MERGE: 'MERGE';
MIN: 'MIN';
MINUS_KW:'MINUS';
MINUTE: 'MINUTE';
MINUTES: 'MINUTES';
MODEL: 'MODEL';
MONTH: 'MONTH';
MONTHS: 'MONTHS';
NAME: 'NAME';
NATURAL: 'NATURAL';
NEXT: 'NEXT';
NFC : 'NFC';
NFD : 'NFD';
NFKC : 'NFKC';
NFKD : 'NFKD';
NO: 'NO';
NONE: 'NONE';
NORMALIZE: 'NORMALIZE';
NOT: 'NOT';
NOTNULL: 'NOTNULL';
NULL: 'NULL';
NULLS: 'NULLS';
OBJECT: 'OBJECT';
OF: 'OF';
OFFSET: 'OFFSET';
OMIT: 'OMIT';
ON: 'ON';
ONE: 'ONE';
ONLY: 'ONLY';
OPTION: 'OPTION';
OPTIONS: 'OPTIONS';
OR: 'OR';
ORDER: 'ORDER';
ORDINALITY: 'ORDINALITY';
OUT: 'OUT';
OUTER: 'OUTER';
OTHERS: 'OTHERS';
OUTPUT: 'OUTPUT';
OUTPUTFORMAT: 'OUTPUTFORMAT';
OVER: 'OVER';
OVERFLOW: 'OVERFLOW';
PARTITION: 'PARTITION';
PARTITIONED: 'PARTITIONED';
PARTITIONS: 'PARTITIONS';
PASSING: 'PASSING';
PAST: 'PAST';
PATH: 'PATH';
PATTERN: 'PATTERN';
PER: 'PER';
PERCENT_KW: 'PERCENT';
PERCENTILE_CONT: 'PERCENTILE_CONT';
PERCENTILE_DISC: 'PERCENTILE_DISC';
PERIOD: 'PERIOD';
PERMUTE: 'PERMUTE';
PG_CATALOG: 'PG_CATALOG';
PIVOT: 'PIVOT';
POSITION: 'POSITION';
POSITIONAL: 'POSITIONAL';
PRECEDING: 'PRECEDING';
PRECISION: 'PRECISION';
PREPARE: 'PREPARE';
PRIOR: 'PRIOR';
PROCEDURE: 'PROCEDURE';
PRIMARY: 'PRIMARY';
PRIVILEGES: 'PRIVILEGES';
PROPERTIES: 'PROPERTIES';
PRUNE: 'PRUNE';
QUALIFY: 'QUALIFY';
QUOTES: 'QUOTES';
RANGE: 'RANGE';
READ: 'READ';
RECURSIVE: 'RECURSIVE';
REFERENCES: 'REFERENCES';
REFRESH: 'REFRESH';
RENAME: 'RENAME';
REPEATABLE: 'REPEATABLE';
REPLACE: 'REPLACE';
RESET: 'RESET';
RESPECT: 'RESPECT';
RESTRICT: 'RESTRICT';
RETURNING: 'RETURNING';
RETURNS: 'RETURNS';
REVOKE: 'REVOKE';
RIGHT: 'RIGHT';
ROLE: 'ROLE';
ROLES: 'ROLES';
ROLLBACK: 'ROLLBACK';
ROLLUP: 'ROLLUP';
ROW: 'ROW';
ROWS: 'ROWS';
RUNNING: 'RUNNING';
S: 'S';
SAMPLE: 'SAMPLE';
SCALAR: 'SCALAR';
SEC: 'SEC';
SECOND: 'SECOND';
SECONDS: 'SECONDS';
SCHEMA: 'SCHEMA';
SCHEMAS: 'SCHEMAS';
SECURITY: 'SECURITY';
SEED: 'SEED';
SEEK: 'SEEK';
SELECT: 'SELECT';
SEMI: 'SEMI';
SEQUENCE: 'SEQUENCE';
SERIALIZABLE: 'SERIALIZABLE';
SESSION: 'SESSION';
SET: 'SET';
SETS: 'SETS';
SHOW: 'SHOW';
SIMILAR: 'SIMILAR';
SNAPSHOT: 'SNAPSHOT';
SOME: 'SOME';
SQL: 'SQL';
STABLE: 'STABLE';
START: 'START';
STATS: 'STATS';
STORED: 'STORED';
STRUCT: 'STRUCT';
SUBSET: 'SUBSET';
SUBSTRING: 'SUBSTRING';
SYSTEM: 'SYSTEM';
SYSTEM_TIME: 'SYSTEM_TIME';
TABLE: 'TABLE';
TABLES: 'TABLES';
TABLESAMPLE: 'TABLESAMPLE';
TEMP: 'TEMP';
TEMPORARY: 'TEMPORARY';
TERMINATED: 'TERMINATED';
TEXT: 'TEXT';
STRING_KW: 'STRING';
THEN: 'THEN';
TIES: 'TIES';
TIME: 'TIME';
TIMESTAMP: 'TIMESTAMP';
TO: 'TO';
TRAILING: 'TRAILING';
TRANSACTION: 'TRANSACTION';
TRIM: 'TRIM';
TRUE: 'TRUE';
TRUNCATE: 'TRUNCATE';
TRY_CAST: 'TRY_CAST';
TUPLE: 'TUPLE';
TYPE: 'TYPE';
UESCAPE: 'UESCAPE';
UNBOUNDED: 'UNBOUNDED';
UNCOMMITTED: 'UNCOMMITTED';
UNCONDITIONAL: 'UNCONDITIONAL';
UNION: 'UNION';
UNIQUE: 'UNIQUE';
UNKNOWN: 'UNKNOWN';
UNMATCHED: 'UNMATCHED';
UNNEST: 'UNNEST';
UNPIVOT: 'UNPIVOT';
UNSIGNED: 'UNSIGNED';
UPDATE: 'UPDATE';
USE: 'USE';
USER: 'USER';
USING: 'USING';
UTF16: 'UTF16';
UTF32: 'UTF32';
UTF8: 'UTF8';
VACUUM: 'VACUUM';
VALIDATE: 'VALIDATE';
VALUE: 'VALUE';
VALUES: 'VALUES';
VARYING: 'VARYING';
VARIADIC: 'VARIADIC';
VERBOSE: 'VERBOSE';
VERSION: 'VERSION';
VIEW: 'VIEW';
VOLATILE: 'VOLATILE';
WEEK: 'WEEK';
WHEN: 'WHEN';
WHERE: 'WHERE';
WINDOW: 'WINDOW';
WITH: 'WITH';
WITHIN: 'WITHIN';
WITHOUT: 'WITHOUT';
WORK: 'WORK';
WRAPPER: 'WRAPPER';
WRITE: 'WRITE';
XZ: 'XZ';
YEAR: 'YEAR';
YEARS: 'YEARS';
YES: 'YES';
ZONE: 'ZONE';
ZSTD: 'ZSTD';

LPAREN: '(';
RPAREN: ')';
LBRACKET: '[';
RBRACKET: ']';
DOT: '.';
EQ: '=';
DOUBLE_EQ: '==';
NSEQ: '<=>';
HENT_START: '/*+';
HENT_END: '*/';
NEQ: '<>' | '!=';
LT: '<';
LTE: '<=';
GT: '>';
GTE: '>=';

PLUS: '+';
JSON_ARROW_TEXT: '->>';
JSON_ARROW: '->';
MINUS: '-';
DOUBLE_STAR: '**';
DOUBLE_SLASH: '//';
ASTERISK: '*';
SLASH: '/';
PERCENT: '%';
CONCAT: '||';
QUESTION_MARK: '?';
SEMI_COLON: ';';
COLON: ':';
DOLLAR: '$';

BITWISE_AND: '&';
BITWISE_OR: '|';
BITWISE_XOR: '#';
BINARY_EXP: '^';
BITWISE_SHIFT_LEFT: '<<';
BITWISE_SHIFT_RIGHT: '>>';
POSIX: '~';
POSIX_LIKE: '~~';
POSIX_ILIKE: '~~*';
POSIX_NOT_LIKE: '!~~';
POSIX_NOT_ILIKE: '!~~*';
POSIX_STAR: '~*';

ESCAPE_SEQUENCE:
	'\\' .
	;

fragment NEWLINE
    : '\r'? '\n'
    ;
STRING
    : ('N')?'\'' (~('\'' | '\\' ) | ESCAPE_SEQUENCE | '\'\'' )* '\''
      (WS* NEWLINE WS* '\'' (~('\'' | '\\' ) | ESCAPE_SEQUENCE | '\'\'' )* '\'')*
    ;
UNICODE_STRING
    : 'U&\'' ( ~'\'' | '\'\'' )* '\''
    ;
DOLLAR_QUOTED_STRING
    : '$$' .*? '$$'
    | '$' [A-Z_] [A-Z0-9_]* '$' .*? '$' [A-Z_] [A-Z0-9_]* '$'
    ;


// Note: we allow any character inside the binary literal and validate
// its a correct literal when the AST is being constructed. This
// allows us to provide more meaningful error messages to the user
BINARY_LITERAL
    :
      'X\'' (~'\'')* '\''
    ;

INTEGER_VALUE
    : DIGIT+
    ;

DECIMAL_VALUE
    : DIGIT+ '.' DIGIT*
    | '.' DIGIT+
    ;

DOUBLE_VALUE
    : DIGIT+ ('.' DIGIT*)? EXPONENT
    | '.' DIGIT+ EXPONENT
    ;
IDENTIFIER
    : (LETTER | '_') (LETTER | DIGIT | '_')*
    ;

DIGIT_IDENTIFIER
    : DIGIT (LETTER | DIGIT | '_')+
    ;

DOLLAR_HASH_IDENTIFIER
    : (LETTER | '_') (LETTER | DIGIT | '_' | '$' | '#')*
    ;

QUOTED_IDENTIFIER
    : '"' ( ~'"' | '""' )* '"'
    ;

VARIABLE
    : '@' IDENTIFIER
    ;

fragment EXPONENT
    : 'E' [+-]? DIGIT+
    ;

fragment DIGIT
    : [0-9]
    ;

fragment LETTER
    : [A-Z]
    ;
SIMPLE_COMMENT
    : '--' ~[\r\n]* '\r'? '\n'? -> channel(HIDDEN)
    ;

BRACKETED_COMMENT
    : '/*' ( BRACKETED_COMMENT | . )*? '*/'      -> channel(HIDDEN)
    ;

WS
    : [ \r\n\t]+ -> channel(HIDDEN)
    ;

// Catch-all for unpaired tokens. Used to process partial inputs.
UNPAIRED_TOKEN
    : '/*'
    | '"'
    | '\''
    ;

// Catch-all for anything we can't recognize.
// We use this to be able to ignore and recover all the text
// when splitting statements with DelimiterLexer
UNRECOGNIZED
    : .
    ;
