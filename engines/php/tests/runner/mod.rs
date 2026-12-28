//! A small project with PHPUnit or Pest from Packagist, to try what works with them.

use std::path::Path;
use std::process::Command;

pub const CART: &str = "<?php
namespace App;
final class Cart
{
    private array $prices = [];
    public function add(int $price): void
    {
        if ($price < 0) {
            throw new \\InvalidArgumentException('no');
        }
        $this->prices[] = $price;
    }
    public function total(): int
    {
        return array_sum($this->prices);
    }
}
";

const PHPUNIT: &str = "<?php
namespace Tests;
use App\\Cart;
use PHPUnit\\Framework\\TestCase;
final class CartTest extends TestCase
{
    public function testTotal(): void
    {
        $cart = new Cart;
        $cart->add(3);
        self::assertSame(3, $cart->total());
    }
}
";

const PEST: &str = "<?php
use App\\Cart;
it('adds', function () {
    $cart = new Cart;
    $cart->add(3);
    expect($cart->total())->toBe(3);
});
";

/// Puts the project into `root` and installs what `SEMADEX_TEST_RUNNER` names, such as
/// `phpunit/phpunit:^9.6`. Gives the path of the program that runs the tests.
pub fn install(root: &Path) -> Option<&'static str> {
    let package = std::env::var("SEMADEX_TEST_RUNNER").ok()?;
    let pest = package.starts_with("pestphp/");
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write(
        "composer.json",
        r#"{"autoload": {"psr-4": {"App\\": "src/"}}, "autoload-dev": {"psr-4": {"Tests\\": "tests/"}}, "config": {"allow-plugins": {"pestphp/pest-plugin": true}}}"#,
    );
    write("phpunit.xml", "<phpunit bootstrap=\"vendor/autoload.php\"><testsuites><testsuite name=\"all\"><directory>tests</directory></testsuite></testsuites></phpunit>\n");
    write("src/Cart.php", CART);
    write("tests/CartTest.php", if pest { PEST } else { PHPUNIT });
    let mut composer = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", "composer"]);
        c
    } else {
        Command::new("composer")
    };
    let installed = composer.args(["require", "--dev", "--no-interaction", "--quiet", &package]).current_dir(root).env("XDEBUG_MODE", "off").status();
    assert!(installed.unwrap().success(), "{package} was not installed");
    Some(if pest { "vendor/bin/pest" } else { "vendor/bin/phpunit" })
}
