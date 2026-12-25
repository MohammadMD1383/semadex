import java.io.IOException;

class Base {
    void direct() throws IOException {}
}

class Child extends Base {
    void /*@direct*/direct() throws Exception {}
}

interface Service {
    void run() throws IOException;
}

class Impl implements Service {
    public void /*@iface*/run() throws Exception {}
}

class GenericBase<T extends Exception> {
    void handle() throws T {}
}

class GenericChild extends GenericBase<IOException> {
    void /*@generic*/handle() throws Exception {}
}
//? diag invalid-override direct
//? diag invalid-override iface
//? diag invalid-override generic
//? diag exact
