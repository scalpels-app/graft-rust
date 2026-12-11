<?php

// Prints what `app graft:check` compares with the Go or Rust app, as JSON: the PHP
// app's resolved config, its routes and commands, the code it marks
// #[Ported], and whether this PHP has the extensions its packages require.
// It boots the app the way artisan does, so cached config is used.

$base = $argv[1] ?? getcwd();
require $base.'/vendor/autoload.php';
$app = require $base.'/bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();

$config = $app->make('config');
$pick = fn (array $keys) => array_combine($keys, array_map(fn ($key) => $config->get($key), $keys));

$routes = [];
foreach ($app->make('router')->getRoutes() as $route) {
    foreach (array_diff($route->methods(), ['HEAD']) as $method) {
        $routes[] = ['method' => $method, 'uri' => '/'.ltrim($route->uri(), '/'), 'action' => $route->getActionName()];
    }
}

// ext-* requirements of the app and every installed package.
$required = [];
$lock = json_decode((string) @file_get_contents($base.'/composer.lock'), true) ?: [];
$root = json_decode((string) @file_get_contents($base.'/composer.json'), true) ?: [];
foreach ([$root, ...($lock['packages'] ?? [])] as $package) {
    foreach (array_keys($package['require'] ?? []) as $name) {
        if (str_starts_with($name, 'ext-')) {
            $required[substr($name, 4)][] = $package['name'] ?? 'the app';
        }
    }
}
$missing = [];
foreach ($required as $extension => $by) {
    if (! extension_loaded($extension)) {
        $missing[$extension] = array_values(array_unique($by));
    }
}

// The app's own commands: classes under app/, and closures in routes/console.php.
$appCommands = [];
foreach (Illuminate\Support\Facades\Artisan::all() as $name => $command) {
    $file = (new ReflectionClass($command))->getFileName() ?: '';
    if ($command instanceof Illuminate\Foundation\Console\ClosureCommand || str_starts_with($file, $base.'/app/')) {
        $appCommands[] = $name;
    }
}

$graft = class_exists(Scalpels\Graft\Manifest::class);

echo json_encode([
    'php' => PHP_VERSION,
    'php_requirement' => $root['require']['php'] ?? null,
    'missing_extensions' => (object) $missing,
    'graft_installed' => $graft,
    'ported' => $graft ? Scalpels\Graft\Manifest::discover($app)->entries : [],
    'commands' => array_keys(Illuminate\Support\Facades\Artisan::all()),
    'app_commands' => $appCommands,
    'routes' => $routes,
    'config' => $pick([
        'app.key', 'app.name',
        'database.default', 'database.redis.options.prefix', 'database.redis.default.database', 'database.redis.cache.database',
        'session.driver', 'session.cookie', 'session.table', 'session.lifetime', 'session.serialization', 'session.connection', 'session.encrypt',
        'cache.default', 'cache.prefix', 'cache.stores.database.table', 'cache.stores.database.lock_table',
        'queue.default', 'queue.connections.database.table', 'queue.failed.table',
    ]) + ['database.driver' => $config->get('database.connections.'.$config->get('database.default').'.driver')],
], JSON_UNESCAPED_SLASHES);
