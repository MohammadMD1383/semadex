//- /app/Base.java
package app;

class Base {
    void han/*@base_handle*/dle(int n) {}
}
//- /app/Handler.java
package app;

interface IntAction { void run(int n); }

class Han/*@handler_type*/dler extends Base {
    @Override
    void han/*@handle*/dle(int n) {}

    void call(Base base, Han/*@param_type*/dler handler) {
        base.han/*@via_base*/dle(1);
        handler.han/*@direct*/dle(2);
        IntAction action = handler::han/*@method_ref*/dle;
    }

    Han/*@return_type*/dler make() {
        return new Han/*@new_handler*/dler();
    }
}
//- /app/Use.java
package app;

class Use {
    Han/*@field_type*/dler field;
}
//? usages handle = via_base:read:method direct:read:method method_ref:unknown:method
//? usages handle declare = handle:unknown:method via_base direct method_ref
//? usages direct = via_base direct method_ref
//? usages handler_type = param_type:read:type return_type:read:type new_handler:read:type field_type:read:type
//? diag none
