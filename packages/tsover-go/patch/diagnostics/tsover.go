/*
 * Copyright 2026 Software Mansion S.A.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package diagnostics

var TsoverOutsideScope = &Message{code: 19000, category: CategoryWarning, key: "Operator_overloading_for_0_is_disabled_outside_of_a_use_tsover_or_use_gpu_scope_19000", text: "Operator overloading for '{0}' is disabled outside of a 'use tsover' or 'use gpu' scope."}

var TsoverDisabled = &Message{code: 19001, category: CategoryWarning, key: "Operator_overloading_for_0_is_disabled_because_tsover_runtime_Slashdisable_has_been_imported_in_the_program_19001", text: "Operator overloading for '{0}' is disabled because \"tsover-runtime/disable\" has been imported in the program."}
