//- /org/lib/Widget.java lib:core open
package org.lib;

public class Widget {
    public void ru/*@run*/n() {}
}
//- /app/Main.java
package app;

import org.lib.Widget;

class Main {
    void go(Widget widget) {
        widget.ru/*@call*/n();
    }
}
//? usages run complete:true = call
//? usages all run complete:false = call
//? usages all run declare complete:false = run call
//? diag none
