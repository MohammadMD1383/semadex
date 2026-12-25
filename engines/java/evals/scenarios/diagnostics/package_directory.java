//? module app
//- /app/src/main/java/com/example/Wrong.java
/*@wrong*/package com.bbb.demo;

import com./*@imp*/;

class Wrong {
}
//- /app/src/main/java/com/example/Use.java
package com.example;

class Use {
}
//- /app/src/test/java/com/example/WrongTest.java root:test
/*@test_wrong*/package com.bbb.test;

class WrongTest {
}
//? diag package-mismatch wrong
//? diag package-mismatch test_wrong
//? diag only package-mismatch
//? complete imp has example
//? complete imp lacks bbb
