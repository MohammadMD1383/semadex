//- /app/First.java
package first;

import java.util./*@unit_type*/List;

class List {}
//- /app/Second.java
import java.util.List;
import java.awt./*@two_imports*/List;

class Second {}
//- /app/Third.java
import java.util./*@unit_and_import*/List;
import java.awt./*@after_unit*/List;

class List {}
//? diag conflicting-import unit_type
//? diag conflicting-import two_imports
//? diag conflicting-import unit_and_import
//? diag conflicting-import after_unit
//? diag exact
