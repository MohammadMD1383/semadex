//- /app/Clean.java
class Clean {
    final int x = 1;
    volatile int y;
    transient int z;
    public void a() {}
    protected void b() {}
    private void c() {}
    static class S {}
    private class P {}
}
//- /app/PublicTop.java
public class PublicTop {}
//- /app/Others.java
abstract class AbstractTop {}
final class FinalTop {}
strictfp class StrictTop {}
//? diag none
