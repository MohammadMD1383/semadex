//- /lombok/Data.java
package lombok;
public @interface Data {}
//- /lombok/Builder.java
package lombok;
public @interface Builder {}
//- /lombok/With.java
package lombok;
public @interface With {}
//- /app/Bean.java
package app;

import lombok.Builder;
import lombok.Data;
import lombok.With;

@Data
@Builder
class Bean {
    @With
    private String ti/*@title*/tle;
}
//- /app/Main.java
package app;

class Main {
    Bean run(Bean bean) {
        Bean built = Bean.builder().ti/*@builder*/tle("x").build();
        bean.setTi/*@setter*/tle("y");
        String read = bean.getTi/*@getter*/tle();
        return bean.withTi/*@wither*/tle("z");
    }
}
//? usages title = builder:write:builder setter:write:setter getter:read:getter wither:write:builder
//? usages title declare = title:unknown:field builder setter getter wither
//? diag none
