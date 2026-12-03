// src/node_constants.cc. The values are this platform's, built in
// realm/constants.rs (natives.constants) with null-prototype objects as Node
// makes them.
define('constants', (env) => env.natives.constants);
